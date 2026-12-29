use crate::fs::{remove_child, Dir, Identity, Stamp};
use crate::jobs::RecoveryCheck;
use crate::names::{absolute_path, component_key, path_key, target_key};
use crate::rar::{extract, ArchiveSource};
use crate::relocation::{owned, reject_steam_tree, same_mount, MoveGuard, MoveRoots};
use crate::trash::Retirement;
use crate::tree::{scan_dir, scan_for_publication, Binding, LivePayload, Tree, TreeWalk};
use crate::{
    problem, Cancellation, EntryCandidate, ImportMode, ImportPlan, Issue, Job, JobId, JobState,
    Limits, Published, Result, RootIdentity, SourceKind, WorkOptions, WorkPhase,
};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub mod download;
const STAGING: &str = ".wdeck-staging";
const MARKER: &str = "owner";
const LOCK: &str = "worker-lock";
pub(crate) const PAYLOAD: &str = "payload";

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
    #[serde(default)]
    pub origin: RootIdentity,
    #[serde(default)]
    pub(crate) downloaded: bool,
    pub(crate) strategy: Strategy,
    pub(crate) source: Binding,
    pub(crate) library: Option<Identity>,
    pub(crate) artifact: Binding,
    pub(crate) tree: Tree,
    pub(crate) archive: Option<ArchiveSource>,
    pub(crate) limits: Limits,
    #[serde(default)]
    approved_move: bool,
}

impl Job {
    pub fn check_roots(
        &self,
        protected: &[PathBuf],
        cancel: &Cancellation,
        downloaded: bool,
    ) -> Result<()> {
        let mut paths = Vec::new();
        if !downloaded {
            paths.push(crate::source_scope_with_kind(&self.plan, self.source_kind)?);
        }
        if let (Some(root), Some(destination)) = (&self.plan.library_root, &self.plan.destination) {
            paths.push(root.join(destination));
        }
        crate::check_disjoint(&paths, protected, cancel)
    }
}

/// Local evidence captured on an I/O worker when the user submits a choice
/// before preparation has sealed a manifest. It grants no filesystem access.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceProof {
    root: Binding,
    entry: Option<Stamp>,
}

impl SourceProof {
    pub fn capture(job: &Job, entry: &Path) -> Result<Self> {
        path_key(entry, Limits::default().depth)?;
        let (_, name, source, root) = open_source(&job.plan, job.source_kind)?;
        let entry = if job.plan.mode == ImportMode::ExtractRar {
            None
        } else {
            let file = if root.directory {
                Dir::from_file(source)?.read_path(entry)?
            } else {
                anyhow::ensure!(
                    entry == Path::new(&name),
                    "entry is outside the selected source"
                );
                source
            };
            let meta = file.metadata()?;
            anyhow::ensure!(meta.is_file() && meta.nlink() == 1, "invalid source entry");
            Some(Stamp::of(&meta))
        };
        Ok(Self { root, entry })
    }

    pub fn matches(&self, prepared: &Prepared, entry: &Path) -> bool {
        self.root == prepared.source
            && self
                .entry
                .is_none_or(|stamp| prepared.entry_stamp(entry) == Some(stamp))
    }
}

impl Prepared {
    // Sealed local, extracted and download manifests are ordered by path.
    // Only candidates are separately sorted by launch preference.
    fn file_item(&self, path: &Path) -> Option<&crate::tree::Item> {
        let files = &self.tree.items;
        let index = files
            .binary_search_by(|item| item.path.as_path().cmp(path))
            .ok()?;
        files.get(index).filter(|item| item.is_file())
    }

    pub fn entry_stamp(&self, path: &Path) -> Option<Stamp> {
        self.file_item(path)?.stamp
    }

    pub fn entry_digest(&self, path: &Path) -> Option<[u8; 32]> {
        self.file_item(path)?.digest
    }

    pub fn archive_recovered(&self) -> bool {
        self.archive
            .as_ref()
            .is_some_and(|archive| archive.recovered)
    }

    /// Revalidate a private payload after a reservation change. This does not
    /// grant publication rights or replace the full verification at publish.
    pub fn recheck_staging(
        &self,
        job: &Job,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<()> {
        cancel.check()?;
        if self.strategy != Strategy::Payload
            || self.job_id != job.id
            || self.generation != job.generation
        {
            return Err(problem(Issue::Review, "stale staging result"));
        }
        let library = open_library(job)?;
        let root = job.plan.library_root.as_deref().unwrap();
        crate::protection::check_library_container(root, &library, protected, cancel)?;
        job.check_roots(protected, cancel, self.downloaded)?;
        let stage = Stage::open(&library, job.id, false)?;
        let (payload, binding) = stage.payload()?;
        if self.library != Some(library.identity()?)
            || binding != self.artifact
            || !matches_prepared_directory(&payload, self)?
        {
            return Err(problem(
                Issue::SourceChanged,
                "private staging directory changed",
            ));
        }
        check_source(job, self)?;
        cancel.check()
    }

    pub fn source_is_directory(&self) -> bool {
        self.source.directory
    }

    /// Only files in the sealed manifest can be offered as manual entries.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.tree
            .items
            .iter()
            .filter(|item| item.is_file())
            .map(|item| item.path.as_path())
    }

    pub fn contains_file(&self, path: &Path) -> bool {
        self.file_item(path).is_some()
    }
}

/// Produced by rechecking a prepared job on an I/O thread. The actor checks
/// the job generation, destination, and handle identities before committing.
pub struct Verified {
    pub(crate) job_id: JobId,
    pub(crate) generation: u64,
    pub(crate) destination: Option<PathBuf>,
    pub(crate) artifact: Binding,
    origin: RootIdentity,
    destination_parents: Vec<Stamp>,
    move_guard: Option<MoveGuard>,
    pub(crate) replacement: Option<Box<Retirement>>,
    live_payload: Option<LivePayload>,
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
    #[serde(default)]
    durable: Option<(RootIdentity, RootIdentity)>,
}

impl Stage {
    fn open(library: &Dir, job: JobId, create: bool) -> Result<Self> {
        Self::open_with_lock(library, job, create, true)
    }

    fn open_recovery(library: &Dir, job: JobId) -> Result<Self> {
        Self::open_with_lock(library, job, false, false)
    }

    fn open_with_lock(
        library: &Dir,
        job: JobId,
        create: bool,
        create_missing_lock: bool,
    ) -> Result<Self> {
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
        let room = match parent.child(&name) {
            Ok(room) => room,
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                Self::create_room(&parent, &name, library, job)?
            }
            Err(error) => return Err(error.into()),
        };
        room.check_private()?;
        let room_identity = room.identity()?;
        let library_identity = library.identity()?;
        let durable = (
            RootIdentity::from_dir(&room)?,
            RootIdentity::from_dir(library)?,
        );
        let marker = room
            .read(OsStr::new(MARKER))
            .map_err(|_| problem(Issue::Review, "unknown staging directory ownership"))?;
        let owner: Owner = serde_json::from_reader(marker.take(4096))
            .map_err(|_| problem(Issue::Review, "invalid staging ownership record"))?;
        let matches = match owner.durable {
            Some(expected) => expected == durable,
            None => owner.room == room_identity && owner.library == library_identity,
        };
        if owner.job != job || !matches {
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
                Err(error) if create_missing_lock && error.kind() == io::ErrorKind::NotFound => {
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
        if parent.child(&name)?.identity()? != room_identity {
            return Err(problem(
                Issue::Review,
                "staging directory changed while opening",
            ));
        }
        Ok(Self {
            parent,
            room,
            name,
            _guard: guard,
        })
    }

    fn create_room(parent: &Dir, name: &OsStr, library: &Dir, job: JobId) -> Result<Dir> {
        // Only publish the formal name after a complete owner record is durable.
        // An interrupted initializer stays outside the job namespace.
        let temporary = OsString::from(format!(".init-{}", uuid::Uuid::new_v4()));
        let room = parent.mkdir(&temporary, 0o700)?;
        room.check_private()?;
        let mut marker = room.create_file(OsStr::new(MARKER), 0o600)?;
        let owner = Owner {
            job,
            room: room.identity()?,
            library: library.identity()?,
            durable: Some((
                RootIdentity::from_dir(&room)?,
                RootIdentity::from_dir(library)?,
            )),
        };
        serde_json::to_writer(&mut marker, &owner)?;
        marker.sync_all()?;
        room.sync()?;
        if parent.child(&temporary)?.identity()? != owner.room {
            return Err(problem(Issue::Review, "staging initializer changed"));
        }
        match parent.rename_noreplace(&temporary, parent, name) {
            Ok(()) => {
                parent.sync()?;
                Ok(room)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if parent.child(&temporary)?.identity()? != owner.room {
                    return Err(problem(Issue::Review, "staging initializer changed"));
                }
                room.unlink(OsStr::new(MARKER), false)?;
                parent.unlink(&temporary, true)?;
                parent.sync()?;
                Ok(parent.child(name)?)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn retire(&self) -> Result<OsString> {
        self.room.sync()?;
        if self.parent.child(&self.name)?.identity()? != self.room.identity()? {
            return Err(problem(
                Issue::Review,
                "staging directory changed during cleanup",
            ));
        }
        let retired = OsString::from(format!(".retired-{}", uuid::Uuid::new_v4()));
        self.parent
            .rename_noreplace(&self.name, &self.parent, &retired)?;
        // Preserve the owner record until the disappearance of the formal name
        // is durable. A crash after this point cannot expose an unowned job room.
        self.parent.sync()?;
        Ok(retired)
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

pub(crate) fn validate_plan(plan: &ImportPlan, allow_move: bool) -> Result<()> {
    absolute_path(&plan.source)?;
    if plan.mode == ImportMode::Move && !allow_move {
        return Err(problem(
            Issue::Unsupported,
            "directory move requires an explicit policy",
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

pub(crate) fn open_source(
    plan: &ImportPlan,
    expected: Option<SourceKind>,
) -> Result<(Dir, OsString, File, Binding)> {
    let result = (|| -> io::Result<_> {
        if matches!(plan.mode, ImportMode::Reference | ImportMode::Move) {
            let parent_path = plan
                .source
                .parent()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
            let name = plan
                .source
                .file_name()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
            let parent = RootIdentity::open_local_dir(parent_path)?;
            let file = parent.read_local_at(name)?;
            Ok((parent, name.to_owned(), file))
        } else {
            let (parent, name) = Dir::follow_parent(&plan.source)?;
            let file = parent.read_at(&name, false)?;
            Ok((parent, name, file))
        }
    })();
    let (parent, name, file) = match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(problem(Issue::SourceUnavailable, "source is unavailable"));
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Err(problem(Issue::UnsafePath, "unsupported source file type"));
        }
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            return Err(problem(
                Issue::Unsupported,
                "network sources must be copied or extracted",
            ));
        }
        result => result?,
    };
    let binding = Binding::of(&file)?;
    if let Some(expected) = expected {
        expected.check(binding.directory)?;
    }
    Ok((parent, name, file, binding))
}

pub(crate) fn open_library(job: &Job) -> Result<Dir> {
    let path = job
        .plan
        .library_root
        .as_ref()
        .ok_or_else(|| problem(Issue::Review, "missing library root"))?;
    let dir = RootIdentity::open_local_dir(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            problem(Issue::SourceUnavailable, "library root is unavailable")
        } else {
            error.into()
        }
    })?;
    let matches = match job.target_root.as_ref() {
        Some(expected) => RootIdentity::from_dir(&dir)? == *expected,
        None => job
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.library)
            .is_some_and(|expected| dir.identity().ok() == Some(expected)),
    };
    if !matches {
        return Err(problem(
            Issue::Review,
            "library mount or directory has changed",
        ));
    }
    Ok(dir)
}

pub(crate) fn walk_source(
    source: File,
    name: &OsStr,
    destination: Option<&Dir>,
    options: &WorkOptions,
    cancel: &Cancellation,
    phase: WorkPhase,
    indexed: bool,
) -> Result<Tree> {
    let mut walk = if indexed {
        TreeWalk::index(options, cancel, phase)
    } else {
        TreeWalk::new(options, cancel, phase)
    };
    let metadata = source.metadata()?;
    if metadata.is_dir() {
        walk.visit_dir(&Dir::from_file(source)?, Path::new(""), destination)?;
    } else {
        walk.input_bytes = Some(metadata.len());
        walk.visit_file(source, Path::new(name), destination.map(|dir| (dir, name)))?;
        if let Some(dir) = destination {
            dir.sync()?;
        }
    }
    walk.finish()
}

/// Run on an I/O thread. An incomplete preparation is safe to retry after
/// the old worker has stopped. Completed content is passed to the actor.
pub fn prepare(job: &Job, options: &WorkOptions, cancel: &Cancellation) -> Result<Prepared> {
    prepare_protected(job, options, cancel, &[])
}

/// Validate the selected library against installed and externally managed
/// roots before creating its private staging directory.
pub fn prepare_protected(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
) -> Result<Prepared> {
    prepare_with_move(job, options, cancel, protected, None)
}

pub fn prepare_move(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
) -> Result<Prepared> {
    if job.plan.mode != ImportMode::Move {
        return Err(problem(Issue::UnsafePath, "expected a move job"));
    }
    prepare_with_move(job, options, cancel, protected, Some(roots))
}

fn prepare_with_move(
    job: &Job,
    options: &WorkOptions,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: Option<&MoveRoots>,
) -> Result<Prepared> {
    if !matches!(job.state, JobState::Pending | JobState::Waiting) {
        return Err(problem(
            Issue::Busy,
            "job cannot prepare files in this state",
        ));
    }
    options.limits.validate()?;
    cancel.check()?;
    validate_plan(&job.plan, roots.is_some())?;
    let (source_parent, source_name, file, source) = open_source(&job.plan, job.source_kind)?;
    let mut archive = None;
    let mut library_identity = None;
    let (strategy, mut tree, artifact, origin) = if job.plan.mode == ImportMode::Reference {
        let origin = if source.directory {
            RootIdentity::from_dir(&Dir::from_file(file.try_clone()?)?)?
        } else {
            RootIdentity::from_dir(&source_parent)?
        };
        let tree = walk_source(
            file,
            &source_name,
            None,
            options,
            cancel,
            WorkPhase::Scan,
            true,
        )?;
        (Strategy::Reference, tree, source, origin)
    } else {
        let library = open_library(job)?;
        crate::protection::check_library_container(
            job.plan.library_root.as_deref().unwrap(),
            &library,
            protected,
            cancel,
        )?;
        if source.directory {
            crate::protection::check_library_container(
                job.plan.library_root.as_deref().unwrap(),
                &library,
                std::slice::from_ref(&job.plan.source),
                cancel,
            )?;
        }
        // A different path may have appeared during the protection checks.
        if RootIdentity::from_dir(&library)? != RootIdentity::from_dir(&open_library(job)?)? {
            return Err(problem(
                Issue::Review,
                "library mount or directory has changed",
            ));
        }
        library_identity = Some(library.identity()?);
        if job.plan.mode == ImportMode::Move {
            if !source.directory {
                return Err(problem(
                    Issue::UnsafePath,
                    "move requires a local game directory",
                ));
            }
            let source_dir = Dir::from_file(file.try_clone()?)?;
            same_mount(&source_dir, &source_parent)?;
            same_mount(&source_dir, &library)?;
            if let Some(roots) = roots {
                roots.check_source(&job.plan.source, &source_dir)?;
                if !roots.allows_library(job.plan.library_root.as_deref().unwrap()) {
                    return Err(problem(
                        Issue::UnsafePath,
                        "move library must be inside Downloads or Games",
                    ));
                }
                crate::check_disjoint(std::slice::from_ref(&job.plan.source), protected, cancel)?;
                owned(&library.metadata()?)?;
            }
            let origin = RootIdentity::from_dir(&source_dir)?;
            let tree = walk_source(
                file,
                &source_name,
                None,
                options,
                cancel,
                WorkPhase::Scan,
                false,
            )?;
            reject_steam_tree(&tree)?;
            (Strategy::Move, tree, source, origin)
        } else {
            cancel.check()?;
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
                archive = Some(extract(
                    &source_parent,
                    &source_name,
                    &stage.room,
                    &payload,
                    options,
                    cancel,
                    crate::rar::Origin::Local,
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
                    false,
                )?
            };
            payload.sync()?;
            stage.room.sync()?;
            stage.parent.sync()?;
            (
                Strategy::Payload,
                tree,
                stage.payload()?.1,
                RootIdentity::from_dir(&payload)?,
            )
        }
    };
    cancel.check()?;
    if open_source(&job.plan, job.source_kind)?.3 != source {
        return Err(problem(
            Issue::SourceChanged,
            "source changed during preparation",
        ));
    }
    if !tree.indexed && job.plan.mode != ImportMode::Copy {
        for item in &mut tree.items {
            // Unlike a copy, this scan reads the exact files exposed by the
            // extractor. Keep only their entry stamps for the final handoff.
            if archive.is_none() || crate::EntryKind::from_name(&item.path).is_none() {
                item.stamp = None;
            }
        }
    }
    Ok(Prepared {
        job_id: job.id,
        generation: job.generation,
        downloaded: false,
        entries: tree.candidates(),
        bytes: tree.bytes,
        origin,
        strategy,
        source,
        library: library_identity,
        artifact,
        tree,
        archive,
        limits: options.limits,
        approved_move: roots.is_some(),
    })
}

pub(crate) fn need_prepared(job: &Job) -> Result<&Prepared> {
    let prepared = job
        .prepared
        .as_ref()
        .ok_or_else(|| problem(Issue::Review, "job has no verified contents"))?;
    if let Some(expected) = job.source_kind {
        expected.check(prepared.source_is_directory())?;
    }
    Ok(prepared)
}

fn matches_prepared_directory(dir: &Dir, prepared: &Prepared) -> Result<bool> {
    if prepared.origin == RootIdentity::default() {
        Ok(dir.identity()? == prepared.artifact.identity)
    } else {
        Ok(RootIdentity::from_dir(dir)? == prepared.origin)
    }
}

/// Open the recorded entry through the same local directory handle whose
/// volume and identity were verified. Descendants cannot cross mounts or use
/// symbolic links. Call only on an explicit read request from an I/O worker.
pub fn open_installed_entry(root: &Path, origin: &RootIdentity, entry: &Path) -> Result<File> {
    absolute_path(root)?;
    absolute_path(entry)?;
    let relative = entry
        .strip_prefix(root)
        .map_err(|_| problem(Issue::UnsafePath, "entry is outside the installation"))?;
    path_key(relative, Limits::default().depth)?;
    let directory = RootIdentity::open_local_dir(root)?;
    if RootIdentity::from_dir(&directory)? != *origin {
        return Err(problem(
            Issue::SourceChanged,
            "installation directory or volume changed",
        ));
    }
    let file = directory.read_path(relative)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(problem(
            Issue::UnsafePath,
            "entry must be a regular non-linked file",
        ));
    }
    Ok(file)
}

pub(crate) fn check_source(
    job: &Job,
    prepared: &Prepared,
) -> Result<(Dir, OsString, File, Binding)> {
    let source = open_source(&job.plan, job.source_kind)?;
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
        .find(|item| item.path == relative && item.is_file())
        .ok_or_else(|| {
            problem(
                Issue::UnsafePath,
                "file is absent from the prepared manifest",
            )
        })?;
    let file = if prepared.strategy == Strategy::Payload {
        let library = open_library(job)?;
        let stage = Stage::open(&library, job.id, false)?;
        let (payload, binding) = stage.payload()?;
        if binding != prepared.artifact
            && !(binding.stamp.same_after_remount(prepared.artifact.stamp)
                && matches_prepared_directory(&payload, prepared)?)
        {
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
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.len() != item.bytes
        || prepared.tree.indexed && item.stamp != Some(Stamp::of(&metadata))
    {
        return Err(problem(Issue::SourceChanged, "preview file has changed"));
    }
    Ok(file)
}

pub fn verify_for_publish(job: &Job, cancel: &Cancellation) -> Result<Verified> {
    verify_with_move(job, cancel, None, false)
}

pub fn verify_move_for_publish(
    job: &Job,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
) -> Result<Verified> {
    if job.plan.mode != ImportMode::Move {
        return Err(problem(Issue::UnsafePath, "expected a move job"));
    }
    verify_with_move(job, cancel, Some((roots, protected)), false)
}

pub(crate) fn verify_with_move(
    job: &Job,
    cancel: &Cancellation,
    move_policy: Option<(&MoveRoots, &[PathBuf])>,
    replacing: bool,
) -> Result<Verified> {
    if job.state != JobState::Ready {
        return Err(problem(Issue::Busy, "job is not ready for publication"));
    }
    let prepared = need_prepared(job)?;
    validate_plan(&job.plan, move_policy.is_some())?;
    if job.plan.mode == ImportMode::Move && !approved_move(prepared) {
        return Err(problem(
            Issue::Review,
            "prepare the move again under the approved roots",
        ));
    }
    cancel.check()?;
    if prepared.strategy != Strategy::Reference && job.plan.destination.is_none() {
        return Err(problem(
            Issue::UnsafePath,
            "select a publication destination",
        ));
    }
    let (source_parent, source_name, source_file, source) = check_source(job, prepared)?;
    // Resolve collisions before hashing potentially large inputs. publication()
    // checks the parent stamps again before any rename is attempted.
    let destination_parents = if let Some(destination) = &job.plan.destination {
        let library = open_library(job)?;
        verify_destination(&library, destination, cancel, replacing)?
    } else {
        Vec::new()
    };
    let mut payload_changes = None;
    let (artifact, tree, origin) = if prepared.strategy == Strategy::Payload {
        if let Some(archive) = &prepared.archive {
            archive.verify(&source_parent, prepared.limits, cancel)?;
        } else if !prepared.downloaded {
            let options = WorkOptions {
                progress: cancel.progress.clone(),
                limits: prepared.limits,
                ..WorkOptions::default()
            };
            let tree = walk_source(
                source_file,
                &source_name,
                None,
                &options,
                cancel,
                WorkPhase::VerifySource,
                false,
            )?;
            if !prepared.tree.matches_content(&tree) {
                return Err(problem(
                    Issue::SourceChanged,
                    "source contents changed after preparation",
                ));
            }
        }
        let library = open_library(job)?;
        let stage = Stage::open(&library, job.id, false)?;
        let (payload, artifact) = stage.payload()?;
        let tree = if replacing {
            scan_dir(&payload, prepared.limits, cancel)?
        } else {
            let (tree, changes) = scan_for_publication(&payload, prepared.limits, cancel)?;
            payload_changes = changes;
            tree
        };
        (artifact, tree, RootIdentity::from_dir(&payload)?)
    } else {
        let origin = if source.directory {
            RootIdentity::from_dir(&Dir::from_file(source_file.try_clone()?)?)?
        } else {
            RootIdentity::from_dir(&source_parent)?
        };
        let options = WorkOptions {
            progress: cancel.progress.clone(),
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
            prepared.strategy == Strategy::Reference && prepared.tree.indexed,
        )?;
        (source, tree, origin)
    };
    let require_old_binding =
        prepared.strategy != Strategy::Payload || prepared.origin == RootIdentity::default();
    if (require_old_binding && artifact != prepared.artifact)
        || !prepared.tree.matches_content(&tree)
    {
        return Err(problem(
            Issue::SourceChanged,
            "prepared contents changed before publication",
        ));
    }
    if prepared.origin != RootIdentity::default() && prepared.origin != origin {
        return Err(problem(
            Issue::SourceChanged,
            "installation directory identity has changed",
        ));
    }
    if check_source(job, prepared)?.3 != source {
        return Err(problem(
            Issue::SourceChanged,
            "source changed during verification",
        ));
    }
    let move_guard = if let Some((roots, protected)) = move_policy {
        let directory = Dir::from_file(source_parent.read(&source_name)?)?;
        Some(MoveGuard::verify(
            roots.clone(),
            &job.plan,
            (&directory, source.stamp),
            &open_library(job)?,
            protected,
            &tree,
            cancel,
        )?)
    } else {
        None
    };
    Ok(Verified {
        job_id: job.id,
        generation: job.generation,
        destination: job.plan.destination.clone(),
        artifact,
        origin,
        destination_parents,
        move_guard,
        replacement: None,
        live_payload: payload_changes.map(|changes| LivePayload { tree, changes }),
    })
}

pub(crate) struct Rename {
    pub(crate) source: Dir,
    pub(crate) source_path: PathBuf,
    pub(crate) source_name: OsString,
    pub(crate) destination: Dir,
    pub(crate) destination_name: OsString,
    expected: Identity,
    _stage: Option<Stage>,
    move_guard: Option<(MoveGuard, Stamp)>,
    pub(crate) replacement: Option<Box<Retirement>>,
    pub(crate) live_payload: Option<LivePayload>,
}

impl Rename {
    pub(crate) fn validate_initial(&self) -> Result<()> {
        let file = self.source.read(&self.source_name)?;
        if Identity::of(&file)? != self.expected {
            return Err(problem(Issue::Review, "rename source was replaced"));
        }
        if let Some((guard, destination_stamp)) = &self.move_guard {
            guard.validate_handles(&Dir::from_file(file)?, &self.destination)?;
            require_destination_stamp(&self.destination, Some(destination_stamp))?;
            if Identity::of(&self.source.read(&self.source_name)?)? != self.expected {
                return Err(problem(
                    Issue::SourceChanged,
                    "move source changed during publication",
                ));
            }
            guard.check_changes()?;
        }
        Ok(())
    }

    pub(crate) fn check_move_fresh(&self) -> Result<()> {
        if let Some((guard, _)) = &self.move_guard {
            guard.check_fresh()?;
            guard.check_changes()?;
        }
        Ok(())
    }

    pub(crate) fn apply(&self) -> Result<()> {
        self.validate_initial()?;
        let publish = || {
            if Identity::of(&self.source.read(&self.source_name)?)? != self.expected {
                return Err(problem(Issue::SourceChanged, "publication source changed"));
            }
            self.check_move_fresh()?;
            self.source.rename_noreplace(
                &self.source_name,
                &self.destination,
                &self.destination_name,
            )?;
            Ok(())
        };
        match &self.replacement {
            Some(old) => old.replace(&self.destination, &self.destination_name, publish),
            None => publish(),
        }
    }

    pub(crate) fn sync(&self) -> Result<()> {
        self.destination.sync()?;
        self.source.sync()?;
        Ok(())
    }
}

pub(crate) fn verify_destination(
    library: &Dir,
    path: &Path,
    cancel: &Cancellation,
    replacing: bool,
) -> Result<Vec<Stamp>> {
    target_key(path)?;
    let mut parents = Vec::new();
    let mut destination = library.clone_handle()?;
    let mut parts = path.components().peekable();
    while let Some(component) = parts.next() {
        cancel.check()?;
        let stamp = Stamp::of(&destination.metadata()?);
        let ancestor = parts.peek().is_some();
        let name = component.as_os_str();
        protect_name(&destination, name, ancestor || replacing, cancel)?;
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

/// Read-only hint for a failed classified import. Never create or claim a
/// directory here. Publication must still check the chosen name atomically.
pub fn suggest_game_folder(
    job: &Job,
    original: &str,
    protected: &[PathBuf],
    cancel: &Cancellation,
) -> Result<Option<String>> {
    let Some((root, dest)) = job
        .plan
        .library_root
        .as_ref()
        .zip(job.plan.destination.as_ref())
    else {
        return Ok(None);
    };
    let Some((category, leaf)) = dest.to_str().and_then(|path| path.split_once('/')) else {
        return Ok(None);
    };
    crate::game_destination(category, leaf)?;
    crate::game_destination(category, original)?;
    let library = open_library(job)?;
    crate::protection::check_library_container(root, &library, protected, cancel)?;
    let parent = root.join(category);
    let mut occupied = std::collections::HashSet::new();
    let mut record = |name: &OsStr| {
        if let Some(key) = name.to_str().and_then(|s| component_key(s).ok()) {
            occupied.insert(key);
        }
    };
    for path in protected {
        cancel.check()?;
        if parent.starts_with(path) {
            return Ok(None);
        }
        if let Ok(rest) = path.strip_prefix(&parent) {
            if let Some(name) = rest.iter().next() {
                record(name);
            }
        }
    }
    protect_name(&library, OsStr::new(category), true, cancel)?;
    match library.child(OsStr::new(category)) {
        Ok(dir) => visit_names(&dir, cancel, |name| {
            record(name);
            Ok(())
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if !occupied.contains(&component_key(leaf)?) {
        return Ok(None);
    }
    // At most N+1 distinct candidates can be needed for N occupied names.
    for n in 2..=occupied.len() + 2 {
        cancel.check()?;
        let suffix = format!(" ({n})");
        let mut stem = original.to_owned();
        while stem.len() + suffix.len() > 240 {
            stem.pop();
        }
        let name = format!("{stem}{suffix}");
        if !occupied.contains(&component_key(&name)?) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

pub(crate) fn protect_name(
    parent: &Dir,
    chosen: &OsStr,
    exact_directory_allowed: bool,
    cancel: &Cancellation,
) -> Result<()> {
    let chosen_key = component_key(chosen.to_str().unwrap())?;
    visit_names(parent, cancel, |existing| {
        if existing == chosen && exact_directory_allowed {
            return Ok(());
        }
        if existing == chosen
            || existing
                .to_str()
                .and_then(|name| component_key(name).ok())
                .is_some_and(|key| key == chosen_key)
        {
            return Err(problem(Issue::Conflict, "publication name is occupied"));
        }
        Ok(())
    })
}

fn visit_names(
    parent: &Dir,
    cancel: &Cancellation,
    mut visit: impl FnMut(&OsStr) -> Result<()>,
) -> Result<()> {
    for (index, entry) in parent.read_dir()?.enumerate() {
        if index == 250_000 {
            return Err(problem(
                Issue::Limit,
                "publication directory has too many entries",
            ));
        }
        cancel.check()?;
        visit(&entry?.file_name())?;
    }
    Ok(())
}

pub(crate) fn publication(job: &Job, verified: Verified) -> Result<(Published, Option<Rename>)> {
    let prepared = need_prepared(job)?;
    if job.state != JobState::Ready
        || verified.job_id != job.id
        || verified.generation != job.generation
        || verified.destination != job.plan.destination
    {
        return Err(problem(Issue::Busy, "publication verification is stale"));
    }
    let mut published = Published {
        job_id: job.id,
        path: job.plan.source.clone(),
        source_retained: prepared.strategy != Strategy::Move && !prepared.downloaded,
        entries: prepared.entries.clone(),
        origin: verified.origin,
    };
    if prepared.strategy == Strategy::Reference {
        let (parent, _, file, binding) = check_source(job, prepared)?;
        let current_origin = if binding.directory {
            RootIdentity::from_dir(&Dir::from_file(file)?)?
        } else {
            RootIdentity::from_dir(&parent)?
        };
        if published.origin != current_origin {
            return Err(problem(
                Issue::SourceChanged,
                "installation directory identity has changed",
            ));
        }
        return Ok((published, None));
    }
    let library = open_library(job)?;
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
    if job.plan.mode == ImportMode::Move {
        if !approved_move(prepared) || verified.move_guard.is_none() {
            return Err(problem(Issue::Review, "move verification is missing"));
        }
        if let Some(guard) = &verified.move_guard {
            guard.validate_target()?;
        }
    }
    let (destination, destination_name) =
        destination_parent(&library, destination_path, &verified.destination_parents)?;
    let move_guard = match verified.move_guard {
        Some(guard) => Some((guard, Stamp::of(&destination.metadata()?))),
        None => None,
    };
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
            source_path: if prepared.strategy == Strategy::Move {
                job.plan.source.clone()
            } else {
                job.plan
                    .library_root
                    .as_ref()
                    .unwrap()
                    .join(STAGING)
                    .join(job.id.to_string())
                    .join(PAYLOAD)
            },
            source_name,
            destination,
            destination_name,
            expected: verified.artifact.identity,
            _stage: stage,
            move_guard,
            replacement: verified.replacement,
            live_payload: verified.live_payload,
        }),
    ))
}

pub fn inspect_recovery(job: &Job, cancel: &Cancellation) -> Result<RecoveryCheck> {
    if job.state != JobState::Publishing {
        return Ok(RecoveryCheck::Unchanged);
    }
    cancel.check()?;
    let prepared = need_prepared(job)?;
    if job.plan.mode == ImportMode::Move && !approved_move(prepared) {
        return Ok(RecoveryCheck::Review);
    }
    let library = open_library(job)?;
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
        let stage = Stage::open_recovery(&library, job.id)?;
        stage.room.has_name(OsStr::new(PAYLOAD))?
    };
    if let Some(file) = target {
        if original || !file.metadata()?.is_dir() {
            return Ok(RecoveryCheck::Review);
        }
        let dir = Dir::from_file(file)?;
        if !matches_prepared_directory(&dir, prepared)?
            || !prepared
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
    let matches = if prepared.strategy == Strategy::Move {
        check_source(job, prepared)?.3 == prepared.artifact
    } else {
        let stage = Stage::open_recovery(&library, job.id)?;
        let (payload, _) = stage.payload()?;
        matches_prepared_directory(&payload, prepared)?
    };
    if !matches {
        return Ok(RecoveryCheck::Review);
    }
    Ok(RecoveryCheck::Retry)
}

pub(crate) fn recovered_publication(job: &Job, cancel: &Cancellation) -> Result<Option<Published>> {
    recovered_publication_with_sync(job, cancel, Dir::sync)
}

fn recovered_publication_with_sync(
    job: &Job,
    cancel: &Cancellation,
    mut sync: impl FnMut(&Dir) -> io::Result<()>,
) -> Result<Option<Published>> {
    let prepared = need_prepared(job)?;
    if job.plan.mode == ImportMode::Move && !approved_move(prepared) {
        return Err(problem(
            Issue::Review,
            "move recovery authorization is missing",
        ));
    }
    let library = open_library(job)?;
    let relative = job.plan.destination.as_ref().unwrap();
    let (target, name) = library.path_parent(relative, false)?;
    let directory = Dir::from_file(target.read(&name)?)?;
    if !matches_prepared_directory(&directory, prepared)? {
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
        sync(&source)?;
    } else {
        let stage = Stage::open_recovery(&library, job.id)?;
        if stage.room.has_name(OsStr::new(PAYLOAD))? {
            return Err(problem(
                Issue::Review,
                "staging payload reappeared during recovery",
            ));
        }
        sync(&stage.room)?;
    }
    sync(&target)?;
    // Legacy jobs use the original prepared manifest as their content proof.
    // Recheck it after both syncs so a slow parent cannot stale the proof.
    if inspect_recovery(job, cancel)? != RecoveryCheck::Register {
        return Ok(None);
    }
    Ok(Some(Published {
        job_id: job.id,
        path: job.plan.library_root.as_ref().unwrap().join(relative),
        source_retained: prepared.strategy != Strategy::Move && !prepared.downloaded,
        entries: prepared.entries.clone(),
        origin: RootIdentity::from_dir(&directory)?,
    }))
}

pub(crate) fn approved_move(prepared: &Prepared) -> bool {
    prepared.approved_move && prepared.strategy == Strategy::Move
}

/// Perform owned-only cleanup after the actor has inhibited publication and
/// signalled/awaited the worker. Flock prevents racing a still-active worker.
pub fn cleanup(job: &Job) -> Result<()> {
    cleanup_protected(job, &[], &Cancellation::default())
}

/// Check the bound library directory without claiming its protected children.
pub fn check_job_library(job: &Job, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
    if let Some(path) = &job.plan.library_root {
        let library = open_library(job)?;
        crate::protection::check_library_container(path, &library, protected, cancel)?;
    }
    Ok(())
}

pub fn cleanup_protected(job: &Job, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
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
    let library = open_library(job)?;
    crate::protection::check_library_container(
        job.plan.library_root.as_deref().unwrap(),
        &library,
        protected,
        cancel,
    )?;
    cancel.check()?;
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
    cancel.check()?;
    stage.clear_payload()?;
    let retired = stage.retire()?;
    stage.room.unlink(OsStr::new(MARKER), false)?;
    stage.room.unlink(OsStr::new(LOCK), false)?;
    if stage.parent.child(&retired)?.identity()? != stage.room.identity()? {
        return Err(problem(Issue::Review, "retired staging directory changed"));
    }
    stage.parent.unlink(&retired, true)?;
    stage.parent.sync()?;
    Ok(())
}

#[cfg(test)]
mod staging_tests {
    use super::*;
    use std::fs;

    #[test]
    fn legacy_recovery_checks_the_manifest_after_sync() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let library = temp.path().join("library");
        fs::create_dir(&source)?;
        fs::create_dir(&library)?;
        fs::write(source.join("entry.exe"), b"original")?;
        let db = rusqlite::Connection::open_in_memory()?;
        crate::install_schema(&db)?;
        let job = crate::create(
            &db,
            &ImportPlan {
                source,
                library_root: Some(library.clone()),
                destination: Some("installed".into()),
                mode: ImportMode::Copy,
            },
        )?;
        let cancel = Cancellation::default();
        let prepared = prepare(&job, &WorkOptions::default(), &cancel)?;
        crate::record_prepared(&db, job.id, &prepared)?;
        assert!(crate::publish(&db, job.id, |_, _| anyhow::bail!(
            "registration interrupted"
        ))
        .is_err());
        let job = crate::load(&db, job.id)?.unwrap();
        assert_eq!(inspect_recovery(&job, &cancel)?, RecoveryCheck::Register);
        let mut synced = 0;
        let published = recovered_publication_with_sync(&job, &cancel, |parent| {
            parent.sync()?;
            synced += 1;
            if synced == 2 {
                fs::write(library.join("installed/entry.exe"), b"modified")?;
            }
            Ok(())
        })?;
        assert_eq!(synced, 2);
        assert!(published.is_none());
        Ok(())
    }

    #[test]
    fn interrupted_initialization_keeps_unknown_directories_and_allows_retry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let library = Dir::open(temp.path())?;
        let parent = library.mkdir(OsStr::new(STAGING), 0o700)?;
        parent.mkdir(OsStr::new(".init-orphan"), 0o700)?;
        let job = uuid::Uuid::new_v4();
        let stage = Stage::open(&library, job, true)?;
        assert!(stage.room.has_name(OsStr::new(MARKER))?);
        assert!(parent.has_name(OsStr::new(".init-orphan"))?);
        Ok(())
    }

    #[test]
    fn interrupted_retirement_never_leaves_an_unowned_formal_room() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let library_path = temp.path().join("library");
        fs::create_dir(&source)?;
        fs::create_dir(&library_path)?;
        let db = rusqlite::Connection::open_in_memory()?;
        crate::install_schema(&db)?;
        let job = crate::create(
            &db,
            &ImportPlan {
                source,
                library_root: Some(library_path.clone()),
                destination: None,
                mode: ImportMode::Copy,
            },
        )?;
        let library = Dir::open(&library_path)?;
        let stage = Stage::open(&library, job.id, true)?;
        let job = crate::request_cancel(&db, job.id)?;
        let retired = stage.retire()?;
        assert!(!stage.parent.has_name(&stage.name)?);
        assert!(stage.room.has_name(OsStr::new(MARKER))?);
        stage.room.unlink(OsStr::new(MARKER), false)?;
        drop(stage);
        // Power loss after removing the marker leaves an unknown tombstone.
        // The job can finish and the unprovable directory remains quarantined.
        cleanup(&job)?;
        assert!(library_path.join(STAGING).join(retired).exists());
        Ok(())
    }
}
