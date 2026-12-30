mod path;
pub(crate) mod payload;
mod recovery;
mod recycle;
pub mod transfer;

pub use path::{private_component, Folder, ListedDirectory, Row};
pub use recovery::{Preservation, PreservedPath};

use crate::fs::{Dir, Stamp};
use crate::operations::evidence::{Evidence, Location};
use crate::relocation::{self, DirectoryGuard};
use crate::{problem, Cancellation, Issue, Limits, Result, WorkOptions};
use path::{changed, unsafe_path};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    NewFolder,
    NewFile,
    Rename,
    Copy,
    Move,
    Trash,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Approved,
    Prepared,
    Published,
    Retired,
    Done,
    KeptBoth,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Object {
    at: Location,
    evidence: Evidence,
}

/// A batch has one history entry and reserves its entire root. Actual object
/// evidence and trash tickets live in individually checkpointed child intents.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MediaBatch {
    pub root: PathBuf,
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    pub pending: usize,
    pub restoring: bool,
    pub restored: usize,
    pub reserved: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<Box<MediaBatch>>,
    id: Uuid,
    pub kind: Kind,
    pub phase: Phase,
    source: Option<Object>,
    destination: Option<Location>,
    #[serde(default)]
    stage_room: Option<payload::StageRoom>,
    staged: Option<payload::Prepared>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preservation: Option<Preservation>,
    result: Option<Object>,
    retirement: Option<recycle::Ticket>,
    restore_ticket: Option<recycle::Ticket>,
    case_intermediate: Option<Location>,
    cross_volume: bool,
    pub bytes: u64,
    pub entries: usize,
    undo_of: Option<Uuid>,
    pub reversible: bool,
}

impl Intent {
    pub fn media_batch(batch: MediaBatch, bytes: u64) -> Self {
        Self {
            entries: batch.total,
            bytes,
            batch: Some(Box::new(batch)),
            id: Uuid::new_v4(),
            kind: Kind::Trash,
            phase: Phase::Approved,
            source: None,
            destination: None,
            stage_room: None,
            staged: None,
            preservation: None,
            result: None,
            retirement: None,
            restore_ticket: None,
            case_intermediate: None,
            cross_volume: false,
            undo_of: None,
            reversible: false,
        }
    }

    pub fn inspect_media_retirement(&mut self, cancel: &Cancellation) -> Result<()> {
        if self.kind != Kind::Trash || self.batch.is_some() || self.undo_of.is_some() {
            return Err(changed());
        }
        if let Err(error) = self.keep_visible(cancel) {
            let ticket = self.retirement.as_ref().ok_or(error)?;
            ticket.receipt_only(self.source.as_ref().ok_or_else(changed)?, cancel)?;
            self.phase = Phase::KeptBoth;
            self.reversible = false;
        }
        Ok(())
    }

    /// Check the entire restore set before moving any member. Execution also
    /// checks the name immediately before its no-replace rename.
    pub fn review_trash_restore(&self, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
        let ticket = self.restore_ticket.as_ref().ok_or_else(changed)?;
        let target = self.destination.as_ref().ok_or_else(changed)?;
        if self.kind != Kind::Trash || !ticket.expected(cancel) {
            return Err(changed());
        }
        check_protection(self, protected, cancel)?;
        target.require_empty(&target.open()?)
    }

    pub fn id(&self) -> Uuid {
        self.id
    }
    pub fn source(&self) -> Option<&Path> {
        self.source.as_ref().map(|source| source.at.path.as_path())
    }
    pub fn destination(&self) -> Option<&Path> {
        self.destination
            .as_ref()
            .map(|target| target.path.as_path())
    }
    pub fn cross_volume(&self) -> bool {
        self.cross_volume
    }
    pub fn staging_path(&self) -> Option<&Path> {
        self.stage_room.as_ref().map(payload::StageRoom::path)
    }

    pub fn undo_of(&self) -> Option<Uuid> {
        self.undo_of
    }
    pub fn admits_undo(&self) -> bool {
        self.phase == Phase::Done && self.reversible && self.undo_of.is_none()
    }
    pub fn complete(&self) -> bool {
        matches!(self.phase, Phase::Done | Phase::KeptBoth)
    }
    pub fn has_published_copy(&self) -> bool {
        self.cross_volume && self.kind == Kind::Move && self.phase == Phase::Published
    }

    pub fn claims(&self) -> impl Iterator<Item = &Path> {
        self.source()
            .into_iter()
            .chain(self.destination())
            .chain(self.batch.as_ref().map(|group| group.root.as_path()))
            .chain(self.case_intermediate.as_ref().map(|at| at.path.as_path()))
    }

    pub fn keep_both(&mut self) -> Result<()> {
        if !self.has_published_copy() {
            return Err(changed());
        }
        self.phase = Phase::KeptBoth;
        self.reversible = false;
        Ok(())
    }
}

pub struct Request<'a> {
    pub kind: Kind,
    pub source: Option<&'a Row>,
    pub target: Option<(&'a Folder, &'a str)>,
}

pub fn review(
    request: Request<'_>,
    protected: &[PathBuf],
    cancel: &Cancellation,
) -> Result<Intent> {
    let Request {
        kind,
        source,
        target,
    } = request;
    let has_source = !matches!(kind, Kind::NewFolder | Kind::NewFile);
    if source.is_some() != has_source || target.is_some() != (kind != Kind::Trash) {
        return Err(unsafe_path());
    }
    let (object, source_dir, bytes, entries) = if let Some(row) = source {
        let (parent, file, at) = row.open(protected, cancel)?;
        let (evidence, tree) = payload::evidence(file, cancel)?;
        (
            Some(Object { at, evidence }),
            Some(parent),
            tree.bytes,
            tree.items.len(),
        )
    } else {
        (None, None, 0, 0)
    };
    let mut case_intermediate = None;
    let mut cross_volume = false;
    let destination = if let Some((folder, name)) = target {
        let same_parent = source_dir.as_ref().is_some_and(|source| {
            folder
                .open_live()
                .and_then(|dir| Ok(dir.identity()? == source.identity()?))
                .unwrap_or(false)
        });
        let allowed_name = source
            .filter(|_| same_parent && kind == Kind::Rename)
            .map(Row::name);
        let (parent, at) = folder.target(name, allowed_name, protected, cancel)?;
        if kind == Kind::Rename && !same_parent {
            return Err(unsafe_path());
        }
        if let (Some(row), Some(original)) = (source, object.as_ref()) {
            cross_volume = row.mount() != parent.mount_id()?;
            if row.name() == name && kind == Kind::Rename {
                return Err(problem(Issue::Conflict, "name is unchanged"));
            }
            if kind == Kind::Rename
                && crate::names::component_key(row.name())? == crate::names::component_key(name)?
            {
                // Case-insensitive volumes may expose the original at both names.
                if let Some(alias) = at.read(&parent)? {
                    original.evidence.check(&alias, false)?;
                }
                let own = format!(".wdeck-save-case-{}", Uuid::new_v4());
                case_intermediate = Some(Location::capture(folder.path().join(&own), &parent)?);
            } else {
                crate::check_disjoint(
                    std::slice::from_ref(&at.path),
                    std::slice::from_ref(&original.at.path),
                    cancel,
                )?;
                at.require_empty(&parent)?;
            }
        } else {
            at.require_empty(&parent)?;
        }
        if kind == Kind::Copy || (kind == Kind::Move && cross_volume) {
            crate::tree::check_space(&parent, bytes, 0)?;
        }
        Some(at)
    } else {
        None
    };
    let reversible = entries < 16_384;
    if !reversible && kind != Kind::Copy {
        return Err(problem(
            Issue::Limit,
            "directory cannot be monitored completely",
        ));
    }
    Ok(Intent {
        batch: None,
        id: Uuid::new_v4(),
        kind,
        phase: Phase::Approved,
        source: object,
        destination,
        stage_room: None,
        staged: None,
        preservation: None,
        result: None,
        retirement: None,
        restore_ticket: None,
        case_intermediate,
        cross_volume,
        bytes,
        entries,
        undo_of: None,
        reversible,
    })
}

fn object_file(object: &Object, renamed: bool) -> Result<(Dir, File)> {
    let dir = object.at.open()?;
    let input = object.at.read(&dir)?.ok_or_else(changed)?;
    object.evidence.check(&input, renamed)?;
    Ok((dir, input))
}

fn guard_object(object: &Object, cancel: &Cancellation) -> Result<Option<DirectoryGuard>> {
    let (_, file) = object_file(object, false)?;
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        let stamp = Stamp::of(&metadata);
        let directory = Dir::from_file(file)?;
        let observed = payload::scan_directory(&directory, cancel)?;
        object
            .evidence
            .check_digest(observed.user_content_digest())?;
        return DirectoryGuard::verify(&object.at.path, &directory, stamp, &observed, cancel)
            .map(Some);
    }
    object
        .evidence
        .check_file_digest(file, Limits::default(), cancel)?;
    relocation::check_files(&[metadata], cancel)?;
    Ok(None)
}

fn refresh_guard(
    guard: &mut Option<DirectoryGuard>,
    object: &Object,
    cancel: &Cancellation,
) -> Result<()> {
    if let Some(guard) = guard {
        guard.recheck_activity(&object.at.path, cancel)?;
        guard.check()?;
    }
    object_file(object, false)?;
    cancel.check()
}

fn check_protection(intent: &Intent, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
    let roots = intent.claims().map(Path::to_path_buf).collect::<Vec<_>>();
    crate::check_disjoint(&roots, protected, cancel)
}

pub struct Execution<'a> {
    pub home: &'a Path,
    pub protected: &'a [PathBuf],
    pub cancel: &'a Cancellation,
    pub options: &'a WorkOptions,
    pub source_scope: Option<&'a crate::MoveSourceScope>,
}

impl Intent {
    /// Checkpoints are durable actor acknowledgements. On timeout, keep the
    /// exact filesystem state for recovery and stop issuing mutations.
    pub fn execute(
        &mut self,
        run: &Execution<'_>,
        mut checkpoint: impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        if self.batch.is_some() || self.phase != Phase::Approved {
            return Err(changed());
        }
        check_protection(self, run.protected, run.cancel)?;
        self.check_source_scope(run.source_scope)?;
        if self.restore_ticket.is_some() {
            return self.execute_restore(run, &mut checkpoint);
        }
        let copied = self.kind == Kind::Copy || (self.kind == Kind::Move && self.cross_volume);
        if copied || matches!(self.kind, Kind::NewFolder | Kind::NewFile) {
            let target = self.destination.as_ref().ok_or_else(changed)?;
            let parent = target.open()?;
            target.require_empty(&parent)?;
            let owned = match self.stage_room.as_ref() {
                Some(owned) => owned.clone(),
                None => {
                    let owned = payload::StageRoom::allocate(self, &parent)?;
                    self.stage_room = Some(owned.clone());
                    checkpoint(self)?;
                    owned
                }
            };
            run.cancel.check()?;
            let staged = payload::stage(self, &owned, run)?;
            self.staged = Some(staged);
            self.phase = Phase::Prepared;
            checkpoint(self)?;
            check_protection(self, run.protected, run.cancel)?;
            run.cancel.check()?;
            let staged = self.staged.as_ref().ok_or_else(changed)?;
            self.result = Some(staged.publish(target, run.cancel)?);
        } else if let Some(source) = &self.source {
            if self.kind != Kind::Trash {
                let target = self.destination.as_ref().ok_or_else(changed)?;
                let mut guard = guard_object(source, run.cancel)?;
                let destination = target.open()?;
                let (old, _) = object_file(source, false)?;
                relocation::same_mount(&old, &destination)?;
                refresh_guard(&mut guard, source, run.cancel)?;
                if let Some(intermediate) = &self.case_intermediate {
                    intermediate.require_empty(&old)?;
                    old.rename_noreplace(source.at.leaf()?, &old, intermediate.leaf()?)?;
                    old.sync()?;
                    // A crash preserves the original under the recorded name.
                    if let Err(error) =
                        old.rename_noreplace(intermediate.leaf()?, &destination, target.leaf()?)
                    {
                        let _ = old.rename_noreplace(intermediate.leaf()?, &old, source.at.leaf()?);
                        let _ = old.sync();
                        return Err(error.into());
                    }
                } else {
                    target.require_empty(&destination)?;
                    old.rename_noreplace(source.at.leaf()?, &destination, target.leaf()?)?;
                }
                old.sync()?;
                destination.sync()?;
                let renamed = Object {
                    at: target.clone(),
                    evidence: source.evidence.clone(),
                };
                self.result = Some(payload::published(&renamed, true, run.cancel)?);
            }
        }
        if self.result.is_some() {
            self.finish_published_staging(run.cancel)?;
            self.phase = Phase::Published;
            checkpoint(self)?;
        }
        if self.kind == Kind::Trash || (self.kind == Kind::Move && self.cross_volume) {
            self.retire_source(run, &mut checkpoint)?;
        }
        self.phase = Phase::Done;
        checkpoint(self)
    }

    pub fn restore_retired_copy(&self) -> Result<Self> {
        if self.kind != Kind::Move || !self.cross_volume || self.phase != Phase::Done {
            return Err(changed());
        }
        let mut restore = self.reverse()?;
        if restore.restore_ticket.is_none() {
            return Err(changed());
        }
        restore.kind = Kind::Trash;
        restore.source = None;
        restore.cross_volume = false;
        restore.case_intermediate = None;
        Ok(restore)
    }

    pub fn reverse(&self) -> Result<Self> {
        if self.batch.is_some() || !self.admits_undo() {
            return Err(changed());
        }
        let id = Uuid::new_v4();
        let mut result = self.clone();
        result.id = id;
        result.phase = Phase::Approved;
        result.undo_of = Some(self.id);
        result.reversible = false;
        result.stage_room = None;
        result.staged = None;
        result.restore_ticket = self.retirement.clone();
        result.retirement = None;
        result.result = None;
        match self.kind {
            Kind::Copy | Kind::NewFolder | Kind::NewFile => {
                result.kind = Kind::Trash;
                result.source = self.result.clone();
                result.destination = None;
                result.cross_volume = false;
            }
            Kind::Rename | Kind::Move => {
                result.kind = Kind::Move;
                result.source = self.result.clone();
                result.destination = self.source.as_ref().map(|source| source.at.clone());
                result.case_intermediate = self.case_intermediate.as_ref().map(|intermediate| {
                    intermediate.alternate_leaf(&format!(".wdeck-save-case-{id}"))
                });
            }
            Kind::Trash => {
                result.source = None;
                result.destination = self.source.as_ref().map(|source| source.at.clone());
            }
        }
        Ok(result)
    }

    fn execute_restore(
        &mut self,
        run: &Execution<'_>,
        checkpoint: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        let ticket = self.restore_ticket.as_ref().ok_or_else(changed)?;
        let restore_to = self.destination.as_ref().ok_or_else(changed)?;
        if let Some(output) = &self.source {
            guard_object(output, run.cancel)?;
        }
        ticket.restore(restore_to, run.cancel)?;
        let mut restored = ticket.object.clone();
        restored.at = restore_to.clone();
        self.result = Some(payload::published(&restored, true, run.cancel)?);
        self.phase = Phase::Published;
        checkpoint(self)?;
        if self.source.is_some() {
            self.retire_source(run, checkpoint)?;
        }
        self.phase = Phase::Done;
        checkpoint(self)
    }

    pub fn finish_cross_volume(
        &mut self,
        run: &Execution<'_>,
        mut checkpoint: impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        if !self.has_published_copy() {
            return Err(changed());
        }
        self.retire_source(run, &mut checkpoint)?;
        self.phase = Phase::Done;
        checkpoint(self)
    }

    fn retire_source(
        &mut self,
        run: &Execution<'_>,
        checkpoint: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        run.cancel.check()?;
        let source = self.source.as_ref().ok_or_else(changed)?;
        if let Some(previous) = self.retirement.as_ref() {
            if previous.expected(run.cancel) {
                self.phase = Phase::Retired;
                return checkpoint(self);
            }
            // A partial operation may already have published the trash info.
            // A new ticket must never replace that recovery evidence.
            previous.unused(source, run.cancel)?;
        }
        check_protection(self, run.protected, run.cancel)?;
        let mut guard = guard_object(source, run.cancel)?;
        let destination_guard = self
            .result
            .as_ref()
            .map(|target| guard_object(target, run.cancel))
            .transpose()?
            .flatten();
        let ticket = recycle::prepare(run.home, source, run.protected, run.cancel)?;
        self.retirement = Some(ticket.record.clone());
        checkpoint(self)?;
        if let Some(guard) = destination_guard.as_ref() {
            guard.unchanged()?;
        }
        if let Some(result) = &self.result {
            object_file(result, false)?;
        }
        refresh_guard(&mut guard, source, run.cancel)?;
        self.check_source_scope(run.source_scope)?;
        ticket.apply(source, run.cancel)?;
        self.phase = Phase::Retired;
        checkpoint(self)
    }

    fn check_source_scope(&self, scope: Option<&crate::MoveSourceScope>) -> Result<()> {
        if let Some(scope) = scope {
            let source = self.source.as_ref().ok_or_else(changed)?;
            let (_, file) = object_file(source, false)?;
            scope.check(&source.at.path, &Dir::from_file(file)?)?;
        }
        Ok(())
    }

    fn finish_published_staging(&mut self, cancel: &Cancellation) -> Result<()> {
        if let Some(room) = self.stage_room.as_ref() {
            room.cleanup_after_publish(cancel)?;
            self.stage_room = None;
        }
        Ok(())
    }

    pub fn inspect(&mut self, cancel: &Cancellation) -> Result<()> {
        if self.complete() {
            return Ok(());
        }
        if let Some(retirement) = &self.retirement {
            if retirement.expected(cancel) {
                self.phase = if self.cross_volume && self.result.is_none() {
                    Phase::Retired
                } else {
                    Phase::Done
                };
                return Ok(());
            }
        }
        if let (Some(ticket), Some(after)) = (&self.restore_ticket, &self.destination) {
            if ticket.restored(after, cancel) {
                let object = Object {
                    at: after.clone(),
                    evidence: ticket.object.evidence.clone(),
                };
                self.result = Some(payload::published(&object, true, cancel)?);
                self.phase = if self.source.is_some() {
                    Phase::Published
                } else {
                    Phase::Done
                };
                return Ok(());
            }
        }
        if self.case_intermediate.is_some() && self.phase == Phase::Approved {
            return self.inspect_case_rename(cancel);
        }
        if let Some(destination) = &self.destination {
            let evidence = self
                .result
                .as_ref()
                .map(|item| (&item.evidence, false))
                .or_else(|| {
                    self.staged
                        .as_ref()
                        .map(|stage| (&stage.object.evidence, true))
                })
                .or_else(|| {
                    self.source
                        .as_ref()
                        .filter(|_| {
                            matches!(self.kind, Kind::Rename | Kind::Move) && !self.cross_volume
                        })
                        .map(|source| (&source.evidence, true))
                });
            if let Some((evidence, renamed)) = evidence {
                let expected = Object {
                    at: destination.clone(),
                    evidence: evidence.clone(),
                };
                if let Ok(found) = payload::published(&expected, renamed, cancel) {
                    self.result = Some(found);
                    self.finish_published_staging(cancel)?;
                    self.phase = if self.kind == Kind::Move && self.cross_volume {
                        Phase::Published
                    } else {
                        Phase::Done
                    };
                }
            }
        }
        Ok(())
    }

    pub fn keep_visible(&mut self, cancel: &Cancellation) -> Result<()> {
        if !self.complete() && self.case_intermediate.is_some() {
            return self.keep_case_without_moving(cancel);
        }
        self.inspect(cancel)?;
        if self.phase == Phase::Prepared && self.staged.is_some() {
            return self.discard_private_stage(cancel);
        }
        if !self.complete() {
            if !self.can_keep_visible() {
                return Err(changed());
            }
            self.verify_keep_recycle(cancel)?;
        }
        if self.phase == Phase::Approved {
            if let Some(room) = self.stage_room.as_ref() {
                room.discard_empty(cancel)?;
                self.stage_room = None;
            }
        }
        if !self.complete() {
            self.phase = Phase::KeptBoth;
            self.reversible = false;
        }
        Ok(())
    }

    pub fn discard_private_stage(&mut self, cancel: &Cancellation) -> Result<()> {
        self.discard_checked_stage(cancel, |_| Ok(()))
    }

    fn discard_checked_stage(
        &mut self,
        cancel: &Cancellation,
        before_delete: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        if !self.can_discard_interrupted_copy() {
            return Err(changed());
        }
        let staged = self.staged.as_ref().ok_or_else(changed)?;
        let mut source_guard = self
            .source
            .as_ref()
            .map(|source| guard_object(source, cancel))
            .transpose()?
            .flatten();
        staged.discard(cancel, || {
            before_delete(self)?;
            if let Some(source) = self.source.as_ref() {
                refresh_guard(&mut source_guard, source, cancel)?;
            }
            cancel.check()
        })?;
        self.staged = None;
        self.stage_room = None;
        self.phase = Phase::KeptBoth;
        self.reversible = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
