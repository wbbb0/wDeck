//! Storage verification specific to a previously registered installation.
use super::*;
use crate::fs::RootIdentity;
use crate::game_destination;
use std::{
    ffi::OsStr,
    fmt,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct CategoryApproval {
    library: Folder,
    category: PathBuf,
    destination: PathBuf,
    issued: Instant,
}

impl fmt::Display for CategoryApproval {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the destination category directory must be created")
    }
}

impl std::error::Error for CategoryApproval {}

impl CategoryApproval {
    fn recheck(&self, library: &Folder, category: &Path, destination: &Path) -> Result<()> {
        if &self.library != library
            || self.category != category
            || self.destination != destination
            || self.issued.elapsed() >= Duration::from_secs(90)
        {
            return Err(changed());
        }
        self.library.open_live()?;
        Ok(())
    }
}

pub struct MoveRequest<'a> {
    pub source: &'a Path,
    pub origin: &'a RootIdentity,
    pub source_scope: &'a crate::MoveSourceScope,
    pub entry: &'a Path,
    pub working: &'a Path,
    pub home: &'a Path,
    pub library: &'a Path,
    pub category: &'a str,
    pub name: &'a str,
    pub category_approval: Option<&'a CategoryApproval>,
}

pub struct ReviewedMove {
    pub intent: Intent,
    pub library: RootIdentity,
    pub target_mount: PathBuf,
    pub available: u64,
}

pub fn needs_cross_volume(
    source: &Path,
    origin: &RootIdentity,
    scope: &crate::MoveSourceScope,
    library: &Path,
    home: &Path,
) -> Result<bool> {
    let source_dir = origin.open_verified(source)?;
    scope.check(source, &source_dir)?;
    let target_dir = Folder::capture(library, home)?.open_live()?;
    Ok(source_dir.mount_id()? != target_dir.mount_id()?)
}

pub fn review_move(
    request: MoveRequest<'_>,
    protected: &[PathBuf],
    cancel: &Cancellation,
) -> Result<ReviewedMove> {
    let MoveRequest {
        source,
        origin,
        source_scope,
        entry,
        working,
        home,
        library,
        category,
        name,
        category_approval,
    } = request;
    if !origin.supports_relocation() || library == Path::new("/") {
        return Err(unsafe_path());
    }
    let source_root = origin.open_verified(source)?;
    source_scope.check(source, &source_root)?;
    check_files(source, origin, entry, working)?;
    let library_folder = Folder::capture(library, home)?;
    let library_dir = library_folder.open_live()?;
    relocation::reject_steam_library(&library_dir)?;
    let managed = RootIdentity::from_dir(&library_dir)?;
    if !managed.supports_relocation() {
        return Err(unsafe_path());
    }
    if source_root.mount_id()? == library_dir.mount_id()? {
        return Err(problem(
            Issue::Unsupported,
            "same-volume relocation uses the existing workflow",
        ));
    }
    let target_path = library.join(game_destination(category, name)?);
    let parent = target_path.parent().ok_or_else(unsafe_path)?;
    let category = parent.file_name().ok_or_else(unsafe_path)?;
    if let Some(approval) = category_approval {
        approval.recheck(&library_folder, parent, &target_path)?;
    }
    match library_dir.child(category) {
        Ok(existing) => relocation::same_mount(&library_dir, &existing)?,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && category_approval.is_some() =>
        {
            crate::check_disjoint(&[parent.to_path_buf()], protected, cancel)?;
            cancel.check()?;
            library_folder.open_live()?;
            match library_dir.mkdir(category, 0o755) {
                Ok(created) => created.sync()?,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    relocation::same_mount(&library_dir, &library_dir.child(category)?)?;
                }
                Err(error) => return Err(error.into()),
            }
            library_dir.sync()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CategoryApproval {
                library: library_folder,
                category: parent.to_path_buf(),
                destination: target_path,
                issued: Instant::now(),
            }
            .into());
        }
        Err(error) => return Err(error.into()),
    }
    let target_folder = Folder::capture(parent, home)?;
    relocation::same_mount(&library_dir, &target_folder.open_live()?)?;
    let source_parent = Folder::capture(source.parent().ok_or_else(unsafe_path)?, home)?;
    let leaf = source
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(unsafe_path)?;
    let row = source_parent
        .rows([leaf.to_owned()])?
        .pop()
        .flatten()
        .ok_or_else(changed)?;
    let (parent, file, _) = row.open(protected, cancel)?;
    if RootIdentity::from_file(&file)? != *origin || parent.mount_id()? != source_root.mount_id()? {
        return Err(changed());
    }
    let leaf = target_path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(unsafe_path)?;
    let intent = review(
        Request {
            kind: Kind::Move,
            source: Some(&row),
            target: Some((&target_folder, leaf)),
        },
        protected,
        cancel,
    )?;
    if !intent.cross_volume() {
        return Err(changed());
    }
    managed.open_verified(library)?;
    Ok(ReviewedMove {
        intent,
        library: managed,
        target_mount: library_dir.local_mount_point()?,
        available: library_dir.available()?,
    })
}

fn check_files(root: &Path, origin: &RootIdentity, entry: &Path, working: &Path) -> Result<()> {
    crate::names::path_key(entry, crate::Limits::default().depth)?;
    crate::open_installed_entry(root, origin, &root.join(entry))?;
    let mut directory = origin.open_verified(root)?;
    for component in working.components() {
        match component {
            std::path::Component::Normal(component) => directory = directory.child(component)?,
            _ => return Err(unsafe_path()),
        }
    }
    Ok(())
}

/// Live evidence is kept only between the worker's recheck and the short
/// SQLite commit. Serialized operation records never grant a new cutover.
pub struct PublishedMove {
    source: Object,
    destination: Object,
    watches: (DirectoryGuard, DirectoryGuard),
    pub origin: RootIdentity,
}

impl PublishedMove {
    pub fn recheck(&self) -> Result<()> {
        self.watches.0.check()?;
        self.watches.1.check()?;
        let (_, _) = object_file(&self.source, false)?;
        let (_, _) = object_file(&self.destination, false)?;
        Ok(())
    }
}

pub struct OldCopy {
    source: Object,
    watch: DirectoryGuard,
    pub origin: RootIdentity,
}

impl OldCopy {
    pub fn recheck(&self) -> Result<()> {
        self.watch.check()?;
        object_file(&self.source, false)?;
        Ok(())
    }
}

impl Intent {
    pub fn verify_old_copy(
        &self,
        entry: &Path,
        working: &Path,
        protected: &[PathBuf],
        cancel: &Cancellation,
    ) -> Result<OldCopy> {
        if self.kind != Kind::Move || !self.cross_volume() || !self.complete() {
            return Err(changed());
        }
        let original = self.source.as_ref().ok_or_else(changed)?;
        crate::check_disjoint(std::slice::from_ref(&original.at.path), protected, cancel)?;
        let source = payload::published(original, true, cancel)?;
        let (_, found) = object_file(&source, false)?;
        let origin = RootIdentity::from_file(&found)?;
        let watch = guard_object(&source, cancel)?.ok_or_else(changed)?;
        check_files(&source.at.path, &origin, entry, working)?;
        let proof = OldCopy {
            source,
            watch,
            origin,
        };
        proof.recheck()?;
        Ok(proof)
    }

    pub fn keep_uncommitted_library_source(
        &mut self,
        origin: &RootIdentity,
        scope: &crate::MoveSourceScope,
        entry: &Path,
        working: &Path,
        cancel: &Cancellation,
    ) -> Result<()> {
        if self.kind != Kind::Move
            || !self.cross_volume()
            || self.complete()
            || self.retirement.is_some()
        {
            return Err(changed());
        }
        let source = self.source().ok_or_else(changed)?;
        cancel.check()?;
        scope.verify(source, origin)?;
        check_files(source, origin, entry, working)?;
        cancel.check()?;
        self.phase = Phase::KeptBoth;
        self.reversible = false;
        Ok(())
    }

    pub fn verify_library_publication(
        &self,
        entry: &Path,
        working: &Path,
        cancel: &Cancellation,
    ) -> Result<PublishedMove> {
        if !self.has_published_copy() {
            return Err(changed());
        }
        let source = self.source.as_ref().ok_or_else(changed)?;
        let destination = self.result.as_ref().ok_or_else(changed)?;
        let mut source_watch = guard_object(source, cancel)?.ok_or_else(changed)?;
        let mut target_watch = guard_object(destination, cancel)?.ok_or_else(changed)?;
        let (_, output) = object_file(destination, false)?;
        let origin = RootIdentity::from_file(&output)?;
        if !origin.supports_relocation() {
            return Err(unsafe_path());
        }
        check_files(&destination.at.path, &origin, entry, working)?;
        source_watch.recheck_activity(&source.at.path, cancel)?;
        target_watch.recheck_activity(&destination.at.path, cancel)?;
        let evidence = PublishedMove {
            source: source.clone(),
            destination: destination.clone(),
            watches: (source_watch, target_watch),
            origin,
        };
        evidence.recheck()?;
        Ok(evidence)
    }

    pub fn resume_library_copy(
        &mut self,
        run: &Execution<'_>,
        mut checkpoint: impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        if self.kind != Kind::Move || !self.cross_volume {
            return Err(unsafe_path());
        }
        self.inspect(run.cancel)?;
        if self.phase != Phase::Done {
            self.check_source_scope(run.source_scope)?;
        }
        match self.phase {
            Phase::Approved => return self.execute(run, checkpoint),
            Phase::Prepared => {
                check_protection(self, run.protected, run.cancel)?;
                let target = self.destination.as_ref().ok_or_else(changed)?;
                self.result = Some(
                    self.staged
                        .as_ref()
                        .ok_or_else(changed)?
                        .publish(target, run.cancel)?,
                );
                self.finish_published_staging(run.cancel)?;
                self.phase = Phase::Published;
                checkpoint(self)?;
            }
            Phase::Published => checkpoint(self)?,
            Phase::Done => return Ok(()),
            _ => return Err(changed()),
        }
        self.finish_cross_volume(run, checkpoint)
    }
}
