//! Reversible removal for explicit post-import cleanup and replacement.
//! No recursive unlink is permitted here. Files are renamed on their original
//! mount, with a durable freedesktop trash record written before each rename.
use crate::fs::{Dir, Identity, Stamp};
use crate::relocation::{check_files, owned, same_mount, DirectoryGuard, MoveRoots};
use crate::tree::{scan_dir, Binding, Tree, TreeWalk};
use crate::work::{
    check_source, need_prepared, open_library, verify_destination, verify_with_move, walk_source,
    Strategy,
};
use crate::{
    check_disjoint, check_job_library, problem, Cancellation, ImportMode, Issue, Job, JobId,
    JobState, Result, RootIdentity, Verified, WorkOptions, WorkPhase,
};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

fn changed() -> anyhow::Error {
    problem(Issue::SourceChanged, "approved filesystem object changed")
}

fn unsafe_path() -> anyhow::Error {
    problem(
        Issue::UnsafePath,
        "no safe local trash location for this selection",
    )
}

pub(crate) fn trash_path(home: &Path) -> PathBuf {
    home.join(".local/share/Trash")
}

fn unique_name(path: &Path, token: Uuid) -> Result<OsString> {
    let original = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(unsafe_path)?;
    let mut name = format!("wDeck-{token}-");
    for ch in original.chars() {
        if name.len() + ch.len_utf8() > 240 {
            break;
        }
        name.push(ch);
    }
    Ok(name.into())
}

pub(crate) fn trash_info(path: &Path) -> Result<String> {
    let mut escaped = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            escaped.push(char::from(b));
        } else {
            write!(escaped, "%{b:02X}")?;
        }
    }
    // The trash specification stores a local timestamp, not UTC.
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut date = std::mem::MaybeUninit::<libc::tm>::uninit();
    if unsafe { libc::localtime_r(&now, date.as_mut_ptr()) }.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let time = unsafe { date.assume_init() };
    Ok(format!(
        "[Trash Info]\nPath={escaped}\nDeletionDate={:04}-{:02}-{:02}T{:02}:{:02}:{:02}\n",
        time.tm_year + 1900,
        time.tm_mon + 1,
        time.tm_mday,
        time.tm_hour,
        time.tm_min,
        time.tm_sec
    ))
}

pub(crate) struct Trash {
    pub(crate) path: PathBuf,
    pub(crate) files: Dir,
    pub(crate) info: Dir,
}

impl Trash {
    fn open<'a>(
        home: &Path,
        parent: &Dir,
        names: impl IntoIterator<Item = &'a OsStr>,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<Self> {
        let mut at = RootIdentity::open_local_dir(home)?;
        same_mount(&at, parent)?;
        owned(&at.metadata()?)?;
        let path = trash_path(home);
        let files_path = path.join("files");
        let info_path = path.join("info");
        let absent = |path: &Path| match RootIdentity::open_local_dir(path) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        };
        let create_files = absent(&files_path)?;
        let create_info = absent(&info_path)?;
        if !protected.is_empty() {
            let mut writes = Vec::new();
            // An existing container only needs its planned leaves checked.
            for name in names {
                writes.push(files_path.join(name));
                writes.push(info_path.join(info_name(name)));
            }
            if create_files {
                writes.push(files_path);
            }
            if create_info {
                writes.push(info_path);
            }
            check_disjoint(&writes, protected, cancel)?;
        }
        cancel.check()?;
        for component in [".local", "share", "Trash"] {
            let next = at.ensure_child(OsStr::new(component), 0o700)?;
            owned(&next.metadata()?)?;
            at.sync()?;
            at = next;
        }
        // Desktop-created Trash folders may be 0755. Never change their
        // permissions. Require ownership and reject group or public writes.
        let open = |name: &str, create| {
            if create {
                at.ensure_child(OsStr::new(name), 0o700)
            } else {
                at.child(OsStr::new(name))
            }
        };
        let files = open("files", create_files)?;
        let info = open("info", create_info)?;
        owned(&files.metadata()?)?;
        owned(&info.metadata()?)?;
        at.sync()?;
        Ok(Self { path, files, info })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let root = RootIdentity::open_local_dir(&self.path)?;
        owned(&root.metadata()?)?;
        for (name, opened) in [("files", &self.files), ("info", &self.info)] {
            owned(&opened.metadata()?)?;
            if root.child(OsStr::new(name))?.identity()? != opened.identity()? {
                return Err(changed());
            }
        }
        Ok(())
    }

    fn record(&self, retire: &Removal) -> Result<Identity> {
        if self.files.has_name(&retire.name)? {
            return Err(problem(Issue::Conflict, "trash destination already exists"));
        }
        let body = trash_info(&retire.path)?;
        let mut meta = self.info.create_file(&retire.info_name(), 0o600)?;
        let identity = Identity::of(&meta)?;
        if let Err(error) = meta
            .write_all(body.as_bytes())
            .and_then(|_| meta.sync_all())
        {
            self.discard_record(retire, identity);
            return Err(error.into());
        }
        Ok(identity)
    }

    fn discard_record(&self, action: &Removal, record: Identity) {
        let name = action.info_name();
        if matches!(self.files.has_name(&action.name), Ok(false))
            && self
                .info
                .read(&name)
                .and_then(|file| Identity::of(&file))
                .is_ok_and(|id| id == record)
        {
            let _ = self.info.unlink(&name, false);
        }
    }
}

pub(crate) struct Removal {
    pub(crate) path: PathBuf,
    pub(crate) name: OsString,
    pub(crate) binding: Binding,
    pub(crate) digest: [u8; 32],
}

fn info_name(name: &OsStr) -> OsString {
    let mut info = name.to_owned();
    info.push(".trashinfo");
    info
}

impl Removal {
    pub(crate) fn info_name(&self) -> OsString {
        info_name(&self.name)
    }

    pub(crate) fn leaf(&self) -> Result<&OsStr> {
        self.path.file_name().ok_or_else(unsafe_path)
    }

    pub(crate) fn preflight(&self, parent: &Dir) -> Result<()> {
        if Binding::of(&parent.read(self.leaf()?)?)? != self.binding {
            return Err(changed());
        }
        Ok(())
    }

    fn restore(&self, parent: &Dir, trash: &Trash) -> Result<()> {
        if Identity::of(&trash.files.read(&self.name)?)? != self.binding.identity {
            return Err(changed());
        }
        trash
            .files
            .rename_noreplace(&self.name, parent, self.leaf()?)?;
        parent.sync()?;
        trash.files.sync()?;
        Ok(())
    }
}

/// Returned to the UI as transient consent material. No token is persisted
/// across restarts and retries cannot authorize a new directory at this path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Replacement {
    pub path: PathBuf,
    pub backup: PathBuf,
    pub bytes: u64,
    id: JobId,
    generation: u64,
    binding: Binding,
    token: Uuid,
    inventory: Arc<Tree>,
}

pub(crate) struct Retirement {
    pub(crate) trash: Trash,
    pub(crate) parent: Identity,
    pub(crate) actions: Vec<Removal>,
    pub(crate) guard: Option<DirectoryGuard>,
}

impl Retirement {
    fn apply(
        &self,
        parent: &Dir,
        before_move: impl Fn() -> Result<()>,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.parent != parent.identity()? {
            return Err(changed());
        }
        let mut recorded = Vec::with_capacity(self.actions.len());
        let mut moved = 0;
        let result = (|| -> Result<()> {
            self.trash.validate()?;
            for action in &self.actions {
                action.preflight(parent)?;
                before_move()?;
                recorded.push(self.trash.record(action)?);
            }
            self.trash.info.sync()?;
            self.trash.validate()?;
            if RootIdentity::open_local_dir(self.actions[0].path.parent().ok_or_else(unsafe_path)?)?
                .identity()?
                != self.parent
            {
                return Err(changed());
            }
            for (action, record) in self.actions.iter().zip(&recorded) {
                action.preflight(parent)?;
                if Identity::of(&self.trash.info.read(&action.info_name())?)? != *record {
                    return Err(changed());
                }
                before_move()?;
                if let Some(guard) = &self.guard {
                    guard.check()?;
                }
                parent.rename_noreplace(action.leaf()?, &self.trash.files, &action.name)?;
                moved += 1;
                if Identity::of(&self.trash.files.read(&action.name)?)? != action.binding.identity {
                    return Err(changed());
                }
            }
            self.trash.files.sync()?;
            parent.sync()?;
            publish()
        })();
        if result.is_err() {
            let mut review = false;
            for (i, (action, record)) in self.actions.iter().zip(recorded).enumerate().rev() {
                if i < moved && action.restore(parent, &self.trash).is_err() {
                    review = true;
                    continue;
                }
                // Never unlink a payload. Only discard this operation's own record.
                self.trash.discard_record(action, record);
            }
            if review {
                return Err(problem(
                    Issue::Review,
                    "check the original path and the system trash",
                ));
            }
        }
        result
    }

    pub(crate) fn replace(
        &self,
        parent: &Dir,
        name: &OsStr,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.actions.len() != 1 || self.actions[0].leaf()? != name || self.guard.is_none() {
            return Err(unsafe_path());
        }
        self.apply(parent, || Ok(()), publish)
    }
}

fn inspect_target(
    job: &Job,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
    token: Uuid,
) -> Result<(Replacement, DirectoryGuard)> {
    if job.state != JobState::Ready || job.plan.mode == ImportMode::Reference {
        return Err(unsafe_path());
    }
    cancel.check()?;
    let prepared = need_prepared(job)?;
    let library = open_library(job)?;
    let base = job.plan.library_root.as_deref().ok_or_else(unsafe_path)?;
    let destination = job.plan.destination.as_deref().ok_or_else(unsafe_path)?;
    let path = base.join(destination);
    roots.check_target(base, &path)?;
    check_job_library(job, protected, cancel)?;
    check_disjoint(std::slice::from_ref(&path), protected, cancel)?;
    check_disjoint(
        std::slice::from_ref(&path),
        std::slice::from_ref(&job.plan.source),
        cancel,
    )?;
    verify_destination(&library, destination, cancel, true)?;
    let (parent, name) = library.path_parent(destination, false)?;
    roots.check_parent(&path, &parent)?;
    let old = parent.read(&name)?;
    let binding = Binding::of(&old)?;
    let old = Dir::from_file(old)?;
    roots.check_source(&path, &old)?;
    let home = roots.home_for(&path)?;
    same_mount(&RootIdentity::open_local_dir(home)?, &parent)?;
    let options = WorkOptions {
        limits: prepared.limits,
        ..Default::default()
    };
    let mut walk = TreeWalk::index(&options, cancel, WorkPhase::Scan);
    walk.visit_dir(&old, Path::new(""), None)?;
    let inventory = walk.finish()?;
    let guard = DirectoryGuard::verify(&path, &old, binding.stamp, &inventory, cancel)?;
    let backup = trash_path(home)
        .join("files")
        .join(unique_name(&path, token)?);
    let candidate = Replacement {
        path,
        backup,
        bytes: inventory.bytes,
        id: job.id,
        generation: job.generation,
        binding,
        token,
        inventory: Arc::new(inventory),
    };
    Ok((candidate, guard))
}

pub fn replacement_candidate(
    job: &Job,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
) -> Result<Replacement> {
    inspect_target(job, cancel, protected, roots, Uuid::new_v4()).map(|(candidate, _)| candidate)
}

pub fn verify_replacement(
    job: &Job,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
    approval: &Replacement,
) -> Result<Verified> {
    if job.id != approval.id
        || job.generation != approval.generation
        || job.plan.mode == ImportMode::Reference
    {
        return Err(changed());
    }
    let (candidate, mut guard) = inspect_target(job, cancel, protected, roots, approval.token)?;
    if &candidate != approval {
        return Err(changed());
    }
    let (parent, _) = Dir::follow_parent(&candidate.path)?;
    let name = candidate
        .backup
        .file_name()
        .ok_or_else(unsafe_path)?
        .to_owned();
    let trash = Trash::open(
        roots.home_for(&candidate.path)?,
        &parent,
        [name.as_os_str()],
        protected,
        cancel,
    )?;
    // Watch the old tree while its recovery digest and the incoming payload
    // are verified. The clock
    // on the incoming MoveGuard only starts at the end of this long pass.
    let policy = (job.plan.mode == ImportMode::Move).then_some((roots, protected));
    let old = parent.child(candidate.path.file_name().ok_or_else(unsafe_path)?)?;
    let digest = scan_dir(&old, need_prepared(job)?.limits, cancel)?.content_digest();
    drop(old);
    let mut verified = verify_with_move(job, cancel, policy, true)?;
    roots.check_parent(&candidate.path, &parent)?;
    guard.recheck_activity(&candidate.path, cancel)?;
    verified.replacement = Some(Box::new(Retirement {
        trash,
        parent: parent.identity()?,
        actions: vec![Removal {
            path: candidate.path,
            name,
            binding: candidate.binding,
            digest,
        }],
        guard: Some(guard),
    }));
    cancel.check()?;
    Ok(verified)
}

/// Pure preview, suitable for the session actor. Actual cleanup always
/// revalidates the source, the installed payload and all open handles.
pub fn cleanup_sources(job: &Job, roots: &MoveRoots) -> Vec<PathBuf> {
    let (Some(prepared), Some(published), Some(library), Some(destination)) = (
        &job.prepared,
        &job.published,
        &job.plan.library_root,
        &job.plan.destination,
    ) else {
        return Vec::new();
    };
    if job.state != JobState::Published
        || prepared.strategy != Strategy::Payload
        || prepared.job_id != job.id
        || prepared.generation != job.generation
        || published.job_id != job.id
        || !published.source_retained
        || prepared.origin == RootIdentity::default()
        || prepared.origin != published.origin
        || library.join(destination) != published.path
        || !roots.allows(&job.plan.source)
    {
        return Vec::new();
    }
    match (job.plan.mode, &prepared.archive) {
        (ImportMode::Copy, None) if prepared.tree.items.iter().all(|item| item.stamp.is_some()) => {
            vec![job.plan.source.clone()]
        }
        (ImportMode::ExtractRar, Some(archive)) => {
            let Some(parent) = job.plan.source.parent() else {
                return Vec::new();
            };
            let mut sources = Vec::new();
            for (name, _) in archive.consumed() {
                if name.file_name() != Some(name.as_os_str()) || !roots.allows(&parent.join(name)) {
                    return Vec::new();
                }
                sources.push(parent.join(name));
            }
            if !sources.contains(&job.plan.source) {
                return Vec::new();
            }
            sources
        }
        _ => Vec::new(),
    }
}

pub fn trash_sources(
    job: &Job,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
) -> Result<PathBuf> {
    let prepared = prepare_trash(job, cancel, protected, roots)?;
    let check_copy = || {
        cancel.check()?;
        prepared.check_installed()
    };
    prepared
        .retirement
        .apply(&prepared.parent, check_copy, check_copy)?;
    Ok(prepared.retirement.trash.path.join("files"))
}

pub(crate) struct PreparedTrash {
    pub(crate) retirement: Retirement,
    pub(crate) parent: Dir,
    pub(crate) installed_path: PathBuf,
    pub(crate) installed_origin: RootIdentity,
    pub(crate) installed_digest: [u8; 32],
    installed_guard: DirectoryGuard,
}

impl PreparedTrash {
    pub(crate) fn check_installed(&self) -> Result<()> {
        if RootIdentity::capture(&self.installed_path)? != self.installed_origin {
            return Err(changed());
        }
        self.installed_guard.unchanged()
    }
}

pub(crate) fn prepare_trash(
    job: &Job,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
) -> Result<PreparedTrash> {
    let sources = cleanup_sources(job, roots);
    if sources.is_empty() {
        return Err(unsafe_path());
    }
    let published = job.published.as_ref().ok_or_else(unsafe_path)?;
    let prepared = need_prepared(job)?;
    cancel.check()?;
    check_disjoint(&sources, protected, cancel)?;
    check_disjoint(&sources, std::slice::from_ref(&published.path), cancel)?;
    let installed = RootIdentity::open_local_dir(&published.path)?;
    let snapshot = Stamp::of(&installed.metadata()?);
    if RootIdentity::from_dir(&installed)? != published.origin {
        return Err(changed());
    }
    let contents = scan_dir(&installed, prepared.limits, cancel)?;
    if !prepared.tree.matches_content(&contents) {
        return Err(changed());
    }
    let installed_guard =
        DirectoryGuard::verify(&published.path, &installed, snapshot, &contents, cancel)?;
    let (parent, source_name, file, source) = check_source(job, prepared)?;
    roots.check_parent(&job.plan.source, &parent)?;
    let home = roots.home_for(&job.plan.source)?;
    let mut expected = Vec::new();
    let mut directory_guard = None;
    if let Some(archive) = &prepared.archive {
        archive.verify(&parent, prepared.limits, cancel)?;
        for (name, stamp) in archive.consumed() {
            expected.push((stamp, archive.content_digest(name).ok_or_else(changed)?));
        }
    } else {
        let options = WorkOptions {
            limits: prepared.limits,
            ..Default::default()
        };
        let tree = walk_source(
            file,
            &source_name,
            None,
            &options,
            cancel,
            WorkPhase::Verify,
            false,
        )?;
        if prepared.tree != tree {
            return Err(changed());
        }
        if source.directory {
            let directory = parent.child(&source_name)?;
            roots.check_source(&job.plan.source, &directory)?;
            directory_guard = Some(DirectoryGuard::verify(
                &job.plan.source,
                &directory,
                source.stamp,
                &tree,
                cancel,
            )?);
        }
        let digest = if source.directory {
            tree.content_digest()
        } else {
            tree.items
                .first()
                .and_then(|item| item.digest)
                .ok_or_else(changed)?
        };
        expected.push((source.stamp, digest));
    }
    let mut files = Vec::new();
    let mut actions = Vec::new();
    if expected.len() != sources.len() {
        return Err(unsafe_path());
    }
    for (path, (stamp, digest)) in sources.into_iter().zip(expected) {
        cancel.check()?;
        let file = parent.read(path.file_name().ok_or_else(unsafe_path)?)?;
        let binding = Binding::of(&file)?;
        let meta = file.metadata()?;
        owned(&meta)?;
        if binding.stamp != stamp
            || binding.directory != source.directory
            || !binding.directory && (!meta.is_file() || meta.nlink() != 1)
        {
            return Err(changed());
        }
        if !binding.directory {
            files.push(meta);
        }
        let name = unique_name(&path, Uuid::new_v4())?;
        actions.push(Removal {
            path,
            name,
            binding,
            digest,
        });
    }
    if !files.is_empty() {
        check_files(&files, cancel)?;
    }
    let trash = Trash::open(
        home,
        &parent,
        actions.iter().map(|action| action.name.as_os_str()),
        protected,
        cancel,
    )?;
    roots.check_parent(&job.plan.source, &parent)?;
    cancel.check()?;
    let batch = Retirement {
        trash,
        parent: parent.identity()?,
        actions,
        guard: directory_guard,
    };
    let prepared = PreparedTrash {
        retirement: batch,
        parent,
        installed_path: published.path.clone(),
        installed_origin: published.origin.clone(),
        installed_digest: contents.content_digest(),
        installed_guard,
    };
    prepared.check_installed()?;
    Ok(prepared)
}
