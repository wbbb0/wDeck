//! Patch inventory, preview and per-file publication. Run on an I/O worker.
//! No value here authorizes publication or replaces the launcher's checks.
use crate::{
    check_disjoint,
    fs::{Dir, Stamp},
    names::{absolute_path, archive_path, component_key, target_key, ArchivePaths},
    problem,
    tree::{scan_patch_inventory, PatchWatch},
    Cancellation, Issue, Limits, Result, RootIdentity,
};
use anyhow::Context;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

mod publish;
mod stage;
pub use publish::{Counts, Prepared, PublishReport};
pub use stage::StageIdentity;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_tests;

// Separate budgets for source paths, names examined on disk and planned paths.
// Limits.entries bounds the associated metadata, even for zero-byte files.
const PATH_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MemberId {
    snapshot: Uuid,
    slot: usize,
}

#[derive(Debug)]
pub struct Member {
    pub id: MemberId,
    pub path: PathBuf,
    /// None denotes a directory, including an implicit archive parent.
    pub bytes: Option<u64>,
    stamp: Option<Stamp>,
}

pub struct Index {
    members: Vec<Member>,
    limits: Limits,
    retained_bytes: usize,
}

fn changed() -> anyhow::Error {
    problem(Issue::SourceChanged, "patch snapshot changed")
}

fn order(path: &Path, file: bool) -> (Option<&Path>, bool, Option<&std::ffi::OsStr>) {
    (path.parent(), file, path.file_name())
}

impl Index {
    fn new(
        limits: Limits,
        entries: impl Iterator<Item = (PathBuf, Option<u64>, Option<Stamp>)>,
        cancel: &Cancellation,
    ) -> Result<Self> {
        cancel.check()?;
        let snapshot = Uuid::new_v4();
        let mut members: Vec<_> = entries
            .map(|(path, bytes, stamp)| Member {
                id: MemberId { snapshot, slot: 0 },
                path,
                bytes,
                stamp,
            })
            .collect();
        // Direct children form one slice, independent of UI pagination.
        cancel.check()?;
        members.sort_unstable_by(|a, b| {
            order(&a.path, a.bytes.is_some()).cmp(&order(&b.path, b.bytes.is_some()))
        });
        cancel.check()?;
        let mut retained_bytes = members.capacity() * std::mem::size_of::<Member>();
        for (slot, member) in members.iter_mut().enumerate() {
            member.id.slot = slot;
            retained_bytes += member.path.capacity();
        }
        cancel.check()?;
        Ok(Self {
            members,
            limits,
            retained_bytes,
        })
    }

    /// For a *completed* listing from a restricted decoder. The adapter must
    /// verify end-of-archive, source identity and entry types before use.
    /// The declared count excludes inferred parents. Never pass preview hints.
    pub fn from_archive<S: AsRef<str>>(
        entries: impl IntoIterator<Item = Result<(S, Option<u64>)>>,
        declared: usize,
        limits: Limits,
        cancel: &Cancellation,
    ) -> Result<Self> {
        limits.validate()?;
        cancel.check()?;
        if declared > limits.entries {
            return Err(problem(Issue::Limit, "too many archive headers"));
        }
        let mut paths = ArchivePaths::new(limits, PATH_BYTES);
        let mut remaining = limits.bytes;
        let mut count = 0;
        for entry in entries {
            cancel.check()?;
            let (name, bytes) = entry?;
            if count >= declared {
                return Err(problem(
                    Issue::Limit,
                    "archive listing exceeds declared limits",
                ));
            }
            let path = archive_path(name.as_ref(), bytes.is_none(), limits.depth)?;
            remaining = remaining
                .checked_sub(bytes.unwrap_or(0))
                .ok_or_else(|| problem(Issue::Limit, "archive exceeds byte limit"))?;
            paths.reserve(&path, bytes)?;
            count += 1;
        }
        cancel.check()?;
        if count != declared || paths.is_empty() {
            return Err(problem(
                Issue::InvalidArchive,
                "incomplete or empty archive listing",
            ));
        }
        Self::new(
            limits,
            paths.into_members().map(|(p, b)| (p, b, None)),
            cancel,
        )
    }

    /// Retained buffer estimate for the session's aggregate draft budget.
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    pub fn member(&self, id: MemberId) -> Result<&Member> {
        self.members
            .get(id.slot)
            .filter(|m| m.id == id)
            .ok_or_else(changed)
    }

    fn directory(&self, parent: Option<MemberId>) -> Result<&Path> {
        let Some(id) = parent else {
            return Ok(Path::new(""));
        };
        let member = self.member(id)?;
        if member.bytes.is_some() {
            return Err(problem(Issue::UnsafePath, "expected a patch directory"));
        }
        Ok(&member.path)
    }

    /// None selects the root. Use the entire slice for select-all and a
    /// subslice for display. A row number alone never identifies a member.
    pub fn children(&self, parent: Option<MemberId>) -> Result<&[Member]> {
        let path = Some(self.directory(parent)?);
        let start = self.members.partition_point(|m| m.path.parent() < path);
        let end = self.members.partition_point(|m| m.path.parent() <= path);
        Ok(&self.members[start..end])
    }

    pub(crate) fn selected(
        &self,
        parent: Option<MemberId>,
        ids: &[MemberId],
    ) -> Result<HashSet<MemberId>> {
        let children = self.children(parent)?;
        if ids.is_empty() || ids.len() > children.len() {
            return Err(problem(Issue::Conflict, "invalid patch selection size"));
        }
        let p = self.directory(parent)?;
        let mut selected = HashSet::with_capacity(ids.len());
        for &id in ids {
            if self.member(id)?.path.parent() != Some(p) || !selected.insert(id) {
                return Err(problem(
                    Issue::Conflict,
                    "expected distinct direct children",
                ));
            }
        }
        Ok(selected)
    }
}

#[derive(Clone)]
pub struct Folder {
    path: PathBuf,
    origin: RootIdentity,
    mount: u64,
    stamp: Stamp,
    index: std::sync::Arc<Index>,
    live_stamps: bool,
}

impl Folder {
    /// Bind the selected folder, including unselected members, to one snapshot.
    pub fn scan(
        path: &Path,
        origin: &RootIdentity,
        limits: Limits,
        cancel: &Cancellation,
    ) -> Result<Self> {
        limits.validate()?;
        absolute_path(path)?;
        cancel.check()?;
        let dir = origin.open_verified(path)?;
        let mount = dir.mount_id()?;
        let stamp = Stamp::of(&dir.metadata()?);
        let (tree, changes) = scan_patch_inventory(&dir, limits, cancel, PATH_BYTES)?;
        let index = Index::new(
            limits,
            tree.items.into_iter().map(|item| {
                let bytes = item.is_file().then_some(item.bytes);
                (item.path, bytes, item.stamp)
            }),
            cancel,
        )?;
        let folder = Self {
            path: path.into(),
            origin: origin.clone(),
            mount,
            stamp,
            index: std::sync::Arc::new(index),
            live_stamps: dir.supports_live_stamps(),
        };
        folder.finish_check(changes.as_ref(), cancel)?;
        Ok(folder)
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    fn open_current(&self) -> Result<Dir> {
        let dir = self.origin.open_verified(&self.path)?;
        if self.mount != dir.mount_id()? || self.stamp != Stamp::of(&dir.metadata()?) {
            return Err(changed());
        }
        Ok(dir)
    }

    fn begin_check(&self, cancel: &Cancellation) -> Result<Option<PatchWatch>> {
        cancel.check()?;
        let dir = self.open_current()?;
        let (tree, changes) = scan_patch_inventory(&dir, self.index.limits, cancel, PATH_BYTES)?;
        let members = &self.index.members;
        if members.len() != tree.items.len() {
            return Err(changed());
        }
        // The walker rejects duplicate names. Compare its inventory with the
        // original sorted slice, without building or sorting a second index.
        for item in tree.items {
            cancel.check()?;
            let key = order(&item.path, item.is_file());
            let slot = members
                .binary_search_by(|m| order(&m.path, m.bytes.is_some()).cmp(&key))
                .map_err(|_| changed())?;
            if members[slot].stamp != item.stamp {
                return Err(changed());
            }
        }
        Ok(changes)
    }

    fn finish_check(&self, changes: Option<&PatchWatch>, cancel: &Cancellation) -> Result<()> {
        cancel.check()?;
        let root = self.open_current()?;
        let current = crate::fs::mount_snapshot()?.1;
        // A bind over a child is invisible to the directory watch. If the
        // namespace changed, resolve the original members without crossing
        // mounts, just as for an incomplete watch. Unrelated mounts are OK.
        if changes.is_none_or(|watch| watch.mount_epoch != current) {
            for member in &self.index.members {
                cancel.check()?;
                let info = root.metadata_path(&member.path).map_err(|e| {
                    if e.raw_os_error() == Some(libc::EXDEV) {
                        changed()
                    } else {
                        e.into()
                    }
                })?;
                if member.stamp != Some(Stamp::of(&info)) || (info.is_file() && info.nlink() != 1) {
                    return Err(changed());
                }
            }
            self.open_current()?;
            if crate::fs::mount_snapshot()?.1 != current {
                return Err(changed());
            }
        }
        if let Some(watch) = changes {
            watch.changes.check()?;
        }
        cancel.check()
    }

    pub fn verify(&self, cancel: &Cancellation) -> Result<()> {
        self.finish_check(self.begin_check(cancel)?.as_ref(), cancel)
    }

    /// Rebuild after every selection or destination change. Compare complete
    /// previews on revalidation, never just counts or displayed filenames.
    pub fn preview(
        &self,
        parent: Option<MemberId>,
        ids: &[MemberId],
        target: Target<'_>,
        cancel: &Cancellation,
    ) -> Result<Preview> {
        self.watched_preview(parent, ids, target, cancel)
            .map(|(plan, _)| plan)
    }

    fn watched_preview(
        &self,
        parent: Option<MemberId>,
        ids: &[MemberId],
        target: Target<'_>,
        cancel: &Cancellation,
    ) -> Result<(Preview, Option<PatchWatch>)> {
        cancel.check()?;
        let selected = self.index.selected(parent, ids)?;
        absolute_path(target.game)?;
        let changes = self.begin_check(cancel)?;
        let game = target.origin.open_verified(target.game)?;
        check_disjoint(
            std::slice::from_ref(&self.path),
            &[target.game.to_owned()],
            cancel,
        )?;
        let mut plan = self.index.plan(parent, &selected, &target, &game, cancel)?;
        if !self.live_stamps {
            plan.selected_digest = Some(stage::selected_digest(self, &plan, cancel)?);
        }
        let mut reopened = target.origin.open_verified(target.game)?;
        if reopened.mount_id()? != plan.mount || Stamp::of(&reopened.metadata()?) != plan.game_stamp
        {
            return Err(changed());
        }
        if let Some((relative, _)) = target.subdirectory {
            for (name, stamp) in relative.iter().zip(&plan.ancestors) {
                reopened = reopened.child(name)?;
                if Stamp::of(&reopened.metadata()?) != *stamp {
                    return Err(changed());
                }
            }
        }
        self.finish_check(changes.as_ref(), cancel)?;
        Ok((plan, changes))
    }
}

/// The launcher owns the game evidence. A user-selected T is relative to
/// that game and must still be the exact directory chosen in the picker.
#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub game: &'a Path,
    pub origin: &'a RootIdentity,
    pub subdirectory: Option<(&'a Path, &'a RootIdentity)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    CreateDirectory,
    MergeDirectory,
    Add,
    Replace,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Change {
    pub member: MemberId,
    /// Relative to the game root, including T.
    pub destination: PathBuf,
    pub action: Action,
    previous: Option<Stamp>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Preview {
    pub changes: Vec<Change>,
    pub added: usize,
    pub replaced: usize,
    pub directories: usize,
    pub bytes: u64,
    /// Estimated staging allocation, including new directories and reserve.
    pub peak_bytes: u64,
    game: PathBuf,
    game_stamp: Stamp,
    mount: u64,
    ancestors: Vec<Stamp>,
    selected_digest: Option<[u8; 32]>,
}

/// Relative location for an in-app error detail. Keep private paths out of logs.
#[derive(Debug)]
pub struct ConflictAt(pub PathBuf);
impl std::fmt::Display for ConflictAt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("patch destination cannot be resolved")
    }
}

struct Planner<'a> {
    index: &'a Index,
    cancel: &'a Cancellation,
    names: NameBudget,
    paths_left: usize,
    block: u64,
    plan: Preview,
}

fn limit() -> anyhow::Error {
    problem(Issue::Limit, "patch preview exceeds limits")
}

fn collision() -> anyhow::Error {
    problem(
        Issue::Conflict,
        "ambiguous or incompatible patch destination",
    )
}

impl Index {
    fn plan(
        &self,
        parent: Option<MemberId>,
        selected: &HashSet<MemberId>,
        target: &Target<'_>,
        game: &Dir,
        cancel: &Cancellation,
    ) -> Result<Preview> {
        let metadata = game.metadata()?;
        let mut planner = Planner {
            index: self,
            cancel,
            names: NameBudget {
                entries_left: self.limits.entries,
                names_left: PATH_BYTES,
            },
            paths_left: PATH_BYTES,
            block: game.filesystem_stats()?.f_frsize.max(1),
            plan: Preview {
                changes: Vec::new(),
                added: 0,
                replaced: 0,
                directories: 0,
                bytes: 0,
                peak_bytes: self.limits.keep_free_bytes,
                game: target.game.into(),
                game_stamp: Stamp::of(&metadata),
                mount: game.mount_id()?,
                ancestors: Vec::new(),
                selected_digest: None,
            },
        };
        stage::staging_parent(&planner.plan)?;
        let mut destination = game.clone_handle()?;
        let mut base = PathBuf::new();
        if let Some((relative, identity)) = target.subdirectory {
            target_key(relative)?;
            for name in relative.iter() {
                let current = planner.names.read(&destination, &base, cancel)?;
                base.push(name);
                require_exact(&current, &base)
                    .and_then(|exists| if exists { Ok(()) } else { Err(changed()) })
                    .with_context(|| ConflictAt(base.clone()))?;
                destination = destination
                    .child(name)
                    .with_context(|| ConflictAt(base.clone()))?;
                let info = destination.metadata()?;
                stage::directory_mode(&info, false).with_context(|| ConflictAt(base.clone()))?;
                planner.plan.ancestors.push(Stamp::of(&info));
            }
            if &RootIdentity::from_dir(&destination)? != identity {
                return Err(changed());
            }
        }
        planner.visit(parent, Some(selected), Some(&destination), &base)?;
        Ok(planner.plan)
    }
}

type Names = HashMap<String, OsString>;

fn require_exact(names: &Names, path: &Path) -> Result<bool> {
    let leaf = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(collision)?;
    match names.get(&component_key(leaf)?) {
        None => Ok(false),
        Some(name) if name == leaf => Ok(true),
        _ => Err(collision()),
    }
}

struct NameBudget {
    entries_left: usize,
    names_left: usize,
}

impl NameBudget {
    // Inspect only directories on routes to selected members. A direct lookup
    // alone misses equivalent siblings on case-sensitive filesystems.
    fn read(&mut self, dir: &Dir, base: &Path, cancel: &Cancellation) -> Result<Names> {
        let mut names = Names::new();
        for entry in dir.read_dir()? {
            cancel.check()?;
            self.entries_left = self.entries_left.checked_sub(1).ok_or_else(limit)?;
            let name = entry?.file_name();
            self.names_left = self.names_left.checked_sub(name.len()).ok_or_else(limit)?;
            let key = name
                .to_str()
                .ok_or_else(collision)
                .and_then(component_key)
                .with_context(|| ConflictAt(base.join(&name)))?;
            if let Some(previous) = names.insert(key, name) {
                return Err(collision()).context(ConflictAt(base.join(previous)));
            }
        }
        Ok(names)
    }
}

impl Planner<'_> {
    fn visit(
        &mut self,
        parent: Option<MemberId>,
        selected: Option<&HashSet<MemberId>>,
        dir: Option<&Dir>,
        base: &Path,
    ) -> Result<()> {
        let children = self.index.children(parent)?;
        let before = dir.map(Dir::metadata).transpose()?;
        if let Some(info) = &before {
            stage::directory_mode(info, false).with_context(|| ConflictAt(base.to_owned()))?;
        }
        if children.is_empty() {
            return Ok(());
        }
        let mut writes = false;
        let names = dir
            .map(|d| self.names.read(d, base, self.cancel))
            .transpose()?
            .unwrap_or_default();
        for member in children {
            self.cancel.check()?;
            if selected.is_some_and(|ids| !ids.contains(&member.id)) {
                continue;
            }
            let name = member.path.file_name().expect("validated member");
            let path = base.join(name);
            self.paths_left = self
                .paths_left
                .checked_sub(path.as_os_str().len())
                .ok_or_else(limit)?;
            let nested = self
                .inspect(member, dir, &names, &path)
                .with_context(|| ConflictAt(path.clone()))?;
            writes |= nested.is_none();
            if member.bytes.is_none() {
                self.visit(Some(member.id), None, nested.as_ref(), &path)?;
            }
        }
        if let (Some(dir), Some(info)) = (dir, before) {
            if writes {
                stage::directory_mode(&info, true).with_context(|| ConflictAt(base.to_owned()))?;
            }
            if Stamp::of(&info) != Stamp::of(&dir.metadata()?) {
                return Err(changed());
            }
        }
        Ok(())
    }

    fn inspect(
        &mut self,
        member: &Member,
        dir: Option<&Dir>,
        names: &Names,
        path: &Path,
    ) -> Result<Option<Dir>> {
        target_key(path)?;
        absolute_path(&self.plan.game.join(path))?;
        let name = path.file_name().ok_or_else(collision)?;
        let mut nested = None;
        let mut previous = None;
        if let Some(dir) = dir {
            if require_exact(names, path)? {
                let file = dir.probe_child(name)?;
                let info = file.metadata()?;
                if member.bytes.is_none() && info.is_dir() {
                    let child = dir.child(name)?;
                    if Stamp::of(&child.metadata()?) != Stamp::of(&info) {
                        return Err(changed());
                    }
                    nested = Some(child);
                } else if member.bytes.is_none() || !info.is_file() || info.nlink() != 1 {
                    return Err(collision());
                } else {
                    stage::replacement_mode(&info)?;
                }
                previous = Some(Stamp::of(&info));
            } else {
                // The filesystem can have different case/normalization rules.
                match dir.probe_child(name) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                    Ok(_) => return Err(collision()),
                }
            }
        }
        let plan = &mut self.plan;
        let (action, blocks) = if let Some(bytes) = member.bytes {
            plan.bytes = plan.bytes.checked_add(bytes).ok_or_else(limit)?;
            let action = if previous.is_some() {
                plan.replaced += 1;
                Action::Replace
            } else {
                plan.added += 1;
                Action::Add
            };
            (action, bytes.div_ceil(self.block))
        } else {
            plan.directories += 1;
            if previous.is_some() {
                (Action::MergeDirectory, 0)
            } else {
                (Action::CreateDirectory, 1)
            }
        };
        plan.peak_bytes = plan
            .peak_bytes
            .checked_add(blocks.checked_mul(self.block).ok_or_else(limit)?)
            .ok_or_else(limit)?;
        plan.changes.push(Change {
            member: member.id,
            destination: path.into(),
            action,
            previous,
        });
        Ok(nested)
    }
}
