use crate::fs::{remove_child, Dir, Identity, Stamp};
use crate::jobs::RecoveryCheck;
use crate::names::{absolute_path, component_key, path_key, target_key};
use crate::rar::{extract, ArchiveSource};
use crate::tree::{scan_dir, Binding, Tree, TreeWalk};
use crate::{
    problem, Cancellation, EntryCandidate, ImportMode, ImportPlan, Issue, Job, JobId, JobState,
    Limits, Published, Result, WorkOptions, WorkPhase,
};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

const STAGING: &str = ".wdeck-staging";
const MARKER: &str = "owner";
const LOCK: &str = "worker-lock";
const PAYLOAD: &str = "payload";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum Strategy {
    Reference,
    Payload,
    Move,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Prepared {
    pub job_id: JobId,
    pub generation: u64,
    pub entries: Vec<EntryCandidate>,
    pub bytes: u64,
    pub(crate) strategy: Strategy,
    pub(crate) source: Binding,
    pub(crate) library: Option<Identity>,
    pub(crate) artifact: Binding,
    pub(crate) tree: Tree,
    pub(crate) archive: Option<ArchiveSource>,
    pub(crate) limits: Limits,
}

impl Prepared {
    pub fn source_is_directory(&self) -> bool {
        self.source.directory
    }

    pub fn contains_file(&self, path: &Path) -> bool {
        self.tree
            .items
            .iter()
            .any(|item| item.path == path && item.digest.is_some())
    }
}

/// Produced by rechecking a prepared job on an I/O thread. The actor checks
/// the job generation, destination, and handle identities before committing.
pub struct Verified {
    pub(crate) job_id: JobId,
    pub(crate) generation: u64,
    pub(crate) destination: Option<PathBuf>,
    artifact: Binding,
    destination_parents: Vec<Stamp>,
}

struct Stage {
    parent: Dir,
    room: Dir,
    name: OsString,
    _guard: File,
}

#[derive(Serialize, Deserialize)]
struct Owner {
    job: JobId,
    room: Identity,
    library: Identity,
}

impl Stage {
    fn open(library: &Dir, job: JobId, create: bool) -> Result<Self> {
        let parent = if create {
            library.ensure_child(OsStr::new(STAGING), 0o700)?
        } else {
            library.child(OsStr::new(STAGING))?
        };
        parent.check_private()?;
        if create {
            library.sync()?;
        }
        let name = OsString::from(job.to_string());
        let mut new_room = false;
        let room = if create {
            match parent.mkdir(&name, 0o700) {
                Ok(room) => {
                    new_room = true;
                    room
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    parent.child(&name)?
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            parent.child(&name)?
        };
        room.check_private()?;
        let room_identity = room.identity()?;
        let library_identity = library.identity()?;
        if new_room {
            let mut marker = room.create_file(OsStr::new(MARKER), 0o600)?;
            serde_json::to_writer(
                &mut marker,
                &Owner {
                    job,
                    room: room_identity,
                    library: library_identity,
                },
            )?;
            marker.sync_all()?;
            room.sync()?;
            parent.sync()?;
        }
        let marker = room
            .read(OsStr::new(MARKER))
            .map_err(|_| problem(Issue::Review, "unknown staging directory ownership"))?;
        let owner: Owner = serde_json::from_reader(marker.take(4096))
            .map_err(|_| problem(Issue::Review, "invalid staging ownership record"))?;
        if owner.job != job || owner.room != room_identity || owner.library != library_identity {
            return Err(problem(
                Issue::Review,
                "unknown staging directory ownership",
            ));
        }
        let guard = if create {
            match room.create_file(OsStr::new(LOCK), 0o600) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    room.read(OsStr::new(LOCK))?
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            match room.read(OsStr::new(LOCK)) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    room.create_file(OsStr::new(LOCK), 0o600)?
                }
                Err(error) => return Err(error.into()),
            }
        };
        if unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Err(problem(Issue::Busy, "a staging worker is still active"));
            }
            return Err(error.into());
        }
        Ok(Self {
            parent,
            room,
            name,
            _guard: guard,
        })
    }

    fn clear_payload(&self) -> Result<()> {
        for name in self.room.entries(32)? {
            if name != MARKER && name != LOCK {
                remove_child(&self.room, &name, 70)?;
            }
        }
        Ok(())
    }

    fn payload(&self) -> Result<(Dir, Binding)> {
        let file = self.room.read(OsStr::new(PAYLOAD))?;
        let binding = Binding::of(&file)?;
        Ok((Dir::from_file(file)?, binding))
    }
}

pub(crate) fn validate_plan(plan: &ImportPlan) -> Result<()> {
    absolute_path(&plan.source)?;
    if plan.mode == ImportMode::Move && !cfg!(test) {
        return Err(problem(
            Issue::Unsupported,
            "directory move is disabled in the current release",
        ));
    }
    match (plan.mode, &plan.library_root, &plan.destination) {
        (ImportMode::Reference, None, None) => Ok(()),
        (ImportMode::Reference, _, _) | (_, None, _) => Err(problem(
            Issue::UnsafePath,
            "the plan's destination does not match the import mode",
        )),
        (_, Some(library), destination) => {
            absolute_path(library)?;
            if library.starts_with(&plan.source) {
                return Err(problem(
                    Issue::UnsafePath,
                    "library root overlaps the source",
                ));
            }
            if let Some(destination) = destination {
                target_key(destination)?;
            }
            Ok(())
        }
    }
}

fn open_source(path: &Path) -> Result<(Dir, OsString, File, Binding)> {
    let result = (|| -> io::Result<_> {
        let (parent, name) = Dir::follow_parent(path)?;
        let file = parent.read_at(&name, true)?;
        Ok((parent, name, file))
    })();
    let (parent, name, file) = match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(problem(Issue::SourceUnavailable, "source is unavailable"));
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Err(problem(Issue::UnsafePath, "unsupported source file type"));
        }
        result => result?,
    };
    let binding = Binding::of(&file)?;
    Ok((parent, name, file, binding))
}

fn open_library(plan: &ImportPlan, expected: Option<Identity>) -> Result<Dir> {
    let path = plan
        .library_root
        .as_ref()
        .ok_or_else(|| problem(Issue::Review, "missing library root"))?;
    let dir = Dir::open(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            problem(Issue::SourceUnavailable, "library root is unavailable")
        } else {
            error.into()
        }
    })?;
    if let Some(expected) = expected {
        if dir.identity()? != expected {
            return Err(problem(
                Issue::Review,
                "library mount or directory has changed",
            ));
        }
    }
    Ok(dir)
}

fn walk_source(
    source: File,
    name: &OsStr,
    destination: Option<&Dir>,
    options: &WorkOptions,
    cancel: &Cancellation,
    phase: WorkPhase,
) -> Result<Tree> {
    let mut walk = TreeWalk::new(options, cancel, phase);
    if source.metadata()?.is_dir() {
        walk.visit_dir(&Dir::from_file(source)?, Path::new(""), destination)?;
    } else {
        walk.visit_file(source, Path::new(name), destination.map(|dir| (dir, name)))?;
        if let Some(dir) = destination {
            dir.sync()?;
        }
    }
    Ok(walk.finish())
}

/// Run on an I/O thread. An incomplete preparation is safe to retry after
/// the old worker has stopped. Completed content is passed to the actor.
pub fn prepare(job: &Job, options: &WorkOptions, cancel: &Cancellation) -> Result<Prepared> {
    if !matches!(job.state, JobState::Pending | JobState::Waiting) {
        return Err(problem(
            Issue::Busy,
            "job cannot prepare files in this state",
        ));
    }
    options.limits.validate()?;
    cancel.check()?;
    validate_plan(&job.plan)?;
    let (source_parent, source_name, file, source) = open_source(&job.plan.source)?;
    let mut archive = None;
    let mut library_identity = None;
    let (strategy, tree, artifact) = if job.plan.mode == ImportMode::Reference {
        let tree = walk_source(file, &source_name, None, options, cancel, WorkPhase::Scan)?;
        (Strategy::Reference, tree, source)
    } else {
        let library = open_library(&job.plan, None)?;
        library_identity = Some(library.identity()?);
        if job.plan.mode == ImportMode::Move
            && source.directory
            && source_parent.mount_id()? == library.mount_id()?
        {
            let tree = walk_source(file, &source_name, None, options, cancel, WorkPhase::Scan)?;
            (Strategy::Move, tree, source)
        } else {
            let stage = Stage::open(&library, job.id, true)?;
            cancel.check()?;
            stage.clear_payload()?;
            let payload = stage.room.mkdir(OsStr::new(PAYLOAD), 0o755)?;
            let tree = if job.plan.mode == ImportMode::ExtractRar {
                if source.directory {
                    return Err(problem(
                        Issue::InvalidArchive,
                        "select a RAR archive or one of its volumes",
                    ));
                }
                let stage_path = job
                    .plan
                    .library_root
                    .as_ref()
                    .unwrap()
                    .join(STAGING)
                    .join(&stage.name);
                archive = Some(extract(
                    &source_parent,
                    &source_name,
                    &stage.room,
                    &stage_path,
                    options,
                    cancel,
                )?);
                scan_dir(&payload, options.limits, cancel)?
            } else {
                walk_source(
                    file,
                    &source_name,
                    Some(&payload),
                    options,
                    cancel,
                    WorkPhase::Copy,
                )?
            };
            payload.sync()?;
            stage.room.sync()?;
            stage.parent.sync()?;
            (Strategy::Payload, tree, stage.payload()?.1)
        }
    };
    cancel.check()?;
    if open_source(&job.plan.source)?.3 != source {
        return Err(problem(
            Issue::SourceChanged,
            "source changed during preparation",
        ));
    }
    Ok(Prepared {
        job_id: job.id,
        generation: job.generation,
        entries: tree.candidates(),
        bytes: tree.bytes,
        strategy,
        source,
        library: library_identity,
        artifact,
        tree,
        archive,
        limits: options.limits,
    })
}

fn need_prepared(job: &Job) -> Result<&Prepared> {
    job.prepared
        .as_ref()
        .ok_or_else(|| problem(Issue::Review, "job has no verified contents"))
}

fn check_source(job: &Job, prepared: &Prepared) -> Result<(Dir, OsString, File, Binding)> {
    let source = open_source(&job.plan.source)?;
    if source.3 != prepared.source {
        return Err(problem(
            Issue::SourceChanged,
            "source changed after preparation",
        ));
    }
    Ok(source)
}

/// Open one manifest-approved regular file for a read-only preview.
pub fn open_preview(job: &Job, relative: &Path) -> Result<File> {
    let prepared = need_prepared(job)?;
    if job.state != JobState::Ready {
        return Err(problem(Issue::Busy, "prepared contents are not available"));
    }
    path_key(relative, prepared.limits.depth)?;
    let item = prepared
        .tree
        .items
        .iter()
        .find(|item| item.path == relative && item.digest.is_some())
        .ok_or_else(|| {
            problem(
                Issue::UnsafePath,
                "file is absent from the prepared manifest",
            )
        })?;
    let file = if prepared.strategy == Strategy::Payload {
        let library = open_library(&job.plan, prepared.library)?;
        let stage = Stage::open(&library, job.id, false)?;
        let (payload, binding) = stage.payload()?;
        if binding != prepared.artifact {
            return Err(problem(Issue::Review, "staging directory has changed"));
        }
        payload.read_path(relative)?
    } else {
        let (_, _, file, binding) = check_source(job, prepared)?;
        if binding.directory {
            Dir::from_file(file)?.read_path(relative)?
        } else {
            file
        }
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != item.bytes {
        return Err(problem(Issue::SourceChanged, "preview file has changed"));
    }
    Ok(file)
}

pub fn verify_for_publish(job: &Job, cancel: &Cancellation) -> Result<Verified> {
    if job.state != JobState::Ready {
        return Err(problem(Issue::Busy, "job is not ready for publication"));
    }
    let prepared = need_prepared(job)?;
    validate_plan(&job.plan)?;
    cancel.check()?;
    if prepared.strategy != Strategy::Reference && job.plan.destination.is_none() {
        return Err(problem(
            Issue::UnsafePath,
            "select a publication destination",
        ));
    }
    let (source_parent, source_name, source_file, source) = check_source(job, prepared)?;
    let (artifact, tree) = if prepared.strategy == Strategy::Payload {
        if let Some(archive) = &prepared.archive {
            archive.verify(&source_parent, prepared.limits, cancel)?;
        } else {
            let options = WorkOptions {
                limits: prepared.limits,
                ..WorkOptions::default()
            };
            let tree = walk_source(
                source_file,
                &source_name,
                None,
                &options,
                cancel,
                WorkPhase::Verify,
            )?;
            if !prepared.tree.matches_content(&tree) {
                return Err(problem(
                    Issue::SourceChanged,
                    "source contents changed after preparation",
                ));
            }
        }
        let library = open_library(&job.plan, prepared.library)?;
        let stage = Stage::open(&library, job.id, false)?;
        let (payload, artifact) = stage.payload()?;
        (artifact, scan_dir(&payload, prepared.limits, cancel)?)
    } else {
        let options = WorkOptions {
            limits: prepared.limits,
            ..WorkOptions::default()
        };
        let tree = walk_source(
            source_file,
            &source_name,
            None,
            &options,
            cancel,
            WorkPhase::Verify,
        )?;
        (source, tree)
    };
    if artifact != prepared.artifact || !prepared.tree.matches_content(&tree) {
        return Err(problem(
            Issue::SourceChanged,
            "prepared contents changed before publication",
        ));
    }
    if check_source(job, prepared)?.3 != source {
        return Err(problem(
            Issue::SourceChanged,
            "source changed during verification",
        ));
    }
    let destination_parents = if let Some(destination) = &job.plan.destination {
        let library = open_library(&job.plan, prepared.library)?;
        verify_destination(&library, destination, cancel)?
    } else {
        Vec::new()
    };
    Ok(Verified {
        job_id: job.id,
        generation: job.generation,
        destination: job.plan.destination.clone(),
        artifact,
        destination_parents,
    })
}

pub(crate) struct Rename {
    source: Dir,
    source_name: OsString,
    destination: Dir,
    destination_name: OsString,
    expected: Identity,
    _stage: Option<Stage>,
}

impl Rename {
    pub(crate) fn apply(&self) -> Result<()> {
        let file = self.source.read(&self.source_name)?;
        if Identity::of(&file)? != self.expected {
            return Err(problem(Issue::Review, "rename source was replaced"));
        }
        self.source.rename_noreplace(
            &self.source_name,
            &self.destination,
            &self.destination_name,
        )?;
        Ok(())
    }

    pub(crate) fn sync(&self) -> Result<()> {
        self.destination.sync()?;
        self.source.sync()?;
        Ok(())
    }
}

fn verify_destination(library: &Dir, path: &Path, cancel: &Cancellation) -> Result<Vec<Stamp>> {
    target_key(path)?;
    let mut parents = Vec::new();
    let mut destination = library.clone_handle()?;
    let mut parts = path.components().peekable();
    while let Some(component) = parts.next() {
        cancel.check()?;
        let stamp = Stamp::of(&destination.metadata()?);
        let ancestor = parts.peek().is_some();
        let name = component.as_os_str();
        protect_name(&destination, name, ancestor, cancel)?;
        require_destination_stamp(&destination, Some(&stamp))?;
        parents.push(stamp);
        if ancestor {
            match destination.child(name) {
                Ok(child) => destination = child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(parents)
}

fn require_destination_stamp(destination: &Dir, expected: Option<&Stamp>) -> Result<()> {
    if let Some(expected) = expected {
        if Stamp::of(&destination.metadata()?) != *expected {
            return Err(problem(
                Issue::Conflict,
                "publication directory changed during verification",
            ));
        }
    }
    Ok(())
}

fn destination_parent(library: &Dir, path: &Path, expected: &[Stamp]) -> Result<(Dir, OsString)> {
    let mut destination = library.clone_handle()?;
    let leaf = path.file_name().unwrap().to_os_string();
    let mut depth = 0;
    for component in path.parent().into_iter().flat_map(Path::components) {
        require_destination_stamp(&destination, expected.get(depth))?;
        let name = component.as_os_str();
        depth += 1;
        destination = if expected.get(depth).is_some() {
            destination.child(name)?
        } else {
            let child = destination.mkdir(name, 0o755)?;
            destination.sync()?;
            child
        };
    }
    require_destination_stamp(&destination, expected.get(depth))?;
    Ok((destination, leaf))
}

fn protect_name(
    parent: &Dir,
    chosen: &OsStr,
    exact_directory_allowed: bool,
    cancel: &Cancellation,
) -> Result<()> {
    let chosen_key = component_key(chosen.to_str().unwrap())?;
    for (index, entry) in parent.read_dir()?.enumerate() {
        if index == 250_000 {
            return Err(problem(
                Issue::Limit,
                "publication directory has too many entries",
            ));
        }
        cancel.check()?;
        let existing = entry?.file_name();
        if existing == chosen && exact_directory_allowed {
            continue;
        }
        if existing == chosen
            || existing
                .to_str()
                .and_then(|name| component_key(name).ok())
                .is_some_and(|key| key == chosen_key)
        {
            return Err(problem(Issue::Conflict, "publication name is occupied"));
        }
    }
    Ok(())
}

pub(crate) fn publication(job: &Job, verified: Verified) -> Result<(Published, Option<Rename>)> {
    let prepared = need_prepared(job)?;
    if job.state != JobState::Ready
        || verified.job_id != job.id
        || verified.generation != job.generation
        || verified.destination != job.plan.destination
        || verified.artifact != prepared.artifact
    {
        return Err(problem(Issue::Busy, "publication verification is stale"));
    }
    let mut published = Published {
        job_id: job.id,
        path: job.plan.source.clone(),
        source_retained: prepared.strategy != Strategy::Move,
        entries: prepared.entries.clone(),
    };
    if prepared.strategy == Strategy::Reference {
        return Ok((published, None));
    }
    let library = open_library(&job.plan, prepared.library)?;
    let destination_path = job
        .plan
        .destination
        .as_ref()
        .ok_or_else(|| problem(Issue::UnsafePath, "select a publication destination"))?;
    published.path = job
        .plan
        .library_root
        .as_ref()
        .unwrap()
        .join(destination_path);
    let (destination, destination_name) =
        destination_parent(&library, destination_path, &verified.destination_parents)?;
    let (source, source_name, stage) = if prepared.strategy == Strategy::Move {
        let (source_parent, source_name, _, _) = check_source(job, prepared)?;
        (source_parent, source_name, None)
    } else {
        let stage = Stage::open(&library, job.id, false)?;
        if stage.payload()?.1 != verified.artifact {
            return Err(problem(
                Issue::SourceChanged,
                "staging changed after verification",
            ));
        }
        (
            stage.room.clone_handle()?,
            OsString::from(PAYLOAD),
            Some(stage),
        )
    };
    Ok((
        published,
        Some(Rename {
            source,
            source_name,
            destination,
            destination_name,
            expected: prepared.artifact.identity,
            _stage: stage,
        }),
    ))
}

pub fn inspect_recovery(job: &Job, cancel: &Cancellation) -> Result<RecoveryCheck> {
    if job.state != JobState::Publishing {
        return Ok(RecoveryCheck::Unchanged);
    }
    cancel.check()?;
    let prepared = need_prepared(job)?;
    let library = open_library(&job.plan, prepared.library)?;
    let relative = job
        .plan
        .destination
        .as_ref()
        .ok_or_else(|| problem(Issue::Review, "missing publication intent destination"))?;
    let target = match library.read_path(relative) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let original = if prepared.strategy == Strategy::Move {
        let (parent, name) = Dir::follow_parent(&job.plan.source)?;
        parent.has_name(&name)?
    } else {
        let stage = Stage::open(&library, job.id, false)?;
        stage.room.has_name(OsStr::new(PAYLOAD))?
    };
    if let Some(file) = target {
        if original
            || Identity::of(&file)? != prepared.artifact.identity
            || !file.metadata()?.is_dir()
        {
            return Ok(RecoveryCheck::Review);
        }
        let dir = Dir::from_file(file)?;
        if !prepared
            .tree
            .matches_content(&scan_dir(&dir, prepared.limits, cancel)?)
        {
            return Ok(RecoveryCheck::Review);
        }
        return Ok(RecoveryCheck::Register);
    }
    if !original {
        return Ok(RecoveryCheck::Review);
    }
    let artifact = if prepared.strategy == Strategy::Move {
        check_source(job, prepared)?.3
    } else {
        Stage::open(&library, job.id, false)?.payload()?.1
    };
    if artifact != prepared.artifact {
        return Ok(RecoveryCheck::Review);
    }
    Ok(RecoveryCheck::Retry)
}

pub(crate) fn recovered_publication(job: &Job) -> Result<Published> {
    let prepared = need_prepared(job)?;
    let library = open_library(&job.plan, prepared.library)?;
    let relative = job.plan.destination.as_ref().unwrap();
    let (target, name) = library.path_parent(relative, false)?;
    let file = target.read(&name)?;
    if Identity::of(&file)? != prepared.artifact.identity {
        return Err(problem(
            Issue::Review,
            "publication target changed during recovery",
        ));
    }
    if prepared.strategy == Strategy::Move {
        let (source, source_name) = Dir::follow_parent(&job.plan.source)?;
        if source.has_name(&source_name)? {
            return Err(problem(
                Issue::Review,
                "move source reappeared during recovery",
            ));
        }
        source.sync()?;
    } else {
        let stage = Stage::open(&library, job.id, false)?;
        if stage.room.has_name(OsStr::new(PAYLOAD))? {
            return Err(problem(
                Issue::Review,
                "staging payload reappeared during recovery",
            ));
        }
        stage.room.sync()?;
    }
    target.sync()?;
    Ok(Published {
        job_id: job.id,
        path: job.plan.library_root.as_ref().unwrap().join(relative),
        source_retained: prepared.strategy != Strategy::Move,
        entries: prepared.entries.clone(),
    })
}

/// Perform owned-only cleanup after the actor has inhibited publication and
/// signalled/awaited the worker. Flock prevents racing a still-active worker.
pub fn cleanup(job: &Job) -> Result<()> {
    if !matches!(
        job.state,
        JobState::CancelPending | JobState::Cancelled | JobState::Published
    ) {
        return Err(problem(Issue::Busy, "job cannot be cleaned in this state"));
    }
    if job.plan.library_root.is_none()
        || job
            .prepared
            .as_ref()
            .is_some_and(|prepared| prepared.strategy != Strategy::Payload)
    {
        return Ok(());
    }
    let library = open_library(
        &job.plan,
        job.prepared.as_ref().and_then(|prepared| prepared.library),
    )?;
    let stage = match Stage::open(&library, job.id, false) {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(())
        }
        stage => stage?,
    };
    stage.clear_payload()?;
    if stage.parent.child(&stage.name)?.identity()? != stage.room.identity()? {
        return Err(problem(
            Issue::Review,
            "staging directory changed during cleanup",
        ));
    }
    stage.room.unlink(OsStr::new(MARKER), false)?;
    stage.room.unlink(OsStr::new(LOCK), false)?;
    stage.parent.unlink(&stage.name, true)?;
    stage.parent.sync()?;
    Ok(())
}
