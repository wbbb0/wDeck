use super::evidence::{changed, ContentCheck};
use super::*;
use crate::fs::{Dir, Stamp};
use crate::relocation::{check_files, owned, same_mount, DirectoryGuard};
use crate::trash::{prepare_trash, trash_info, trash_path, Retirement as LiveRetirement};
use crate::tree::{scan_dir, Binding, LivePayload};
use crate::work::{need_prepared, protect_name, publication};
use crate::{
    check_disjoint, issue, lexical_overlap, problem, verify_for_publish, Cancellation, ImportMode,
    Result, Verified,
};
use std::cell::Cell;
use std::collections::HashSet;

impl OperationIntent {
    fn new(job: &Job, kind: OperationKind, limits: Limits) -> Self {
        Self {
            id: Uuid::new_v4(),
            job_id: job.id,
            generation: job.generation,
            plan: job.plan.clone(),
            kind,
            paths: if job.prepared.as_ref().is_some_and(|p| p.downloaded) {
                Vec::new()
            } else {
                vec![job.plan.source.clone()]
            },
            limits,
            publication: None,
            retirements: Vec::new(),
            installed: None,
            previous_published: job.published.clone(),
            restore_attempt: None,
        }
    }

    fn add_retirements(
        &mut self,
        parent: &Dir,
        retirement: &LiveRetirement,
        cancel: &Cancellation,
    ) -> Result<Vec<File>> {
        if retirement.parent != parent.identity()? {
            return Err(changed());
        }
        retirement.trash.validate()?;
        let mut info_files = Vec::with_capacity(retirement.actions.len());
        for action in &retirement.actions {
            cancel.check()?;
            action.preflight(parent)?;
            let from = Location::capture(action.path.clone(), parent)?;
            let to = Location::capture(
                retirement.trash.path.join("files").join(&action.name),
                &retirement.trash.files,
            )?;
            to.require_empty(&retirement.trash.files)?;
            let info = Location::capture(
                retirement.trash.path.join("info").join(action.info_name()),
                &retirement.trash.info,
            )?;
            let evidence = Evidence::capture(&parent.read(action.leaf()?)?, Some(action.digest))?;
            action.preflight(parent)?;
            let (info, file) =
                TrashInfo::prepare(info, &retirement.trash.info, trash_info(&action.path)?)?;
            self.paths.extend([
                from.path.clone(),
                to.path.clone(),
                info.location.path.clone(),
            ]);
            self.retirements.push(Retirement {
                from,
                to,
                info,
                evidence,
            });
            info_files.push(file);
        }
        Ok(info_files)
    }

    fn normalize_paths(&mut self) {
        self.paths.sort_unstable();
        self.paths.dedup();
    }

    fn protected_candidates(&self) -> impl Iterator<Item = &PathBuf> {
        // This operation only reads its own private stage and installed copy.
        let stage = if matches!(self.plan.mode, ImportMode::Copy | ImportMode::ExtractRar) {
            self.publication
                .as_ref()
                .map(|publication| &publication.from.path)
        } else {
            None
        };
        let installed = self
            .installed
            .as_ref()
            .map(|installed| &installed.location.path);
        self.paths
            .iter()
            .filter(move |path| Some(*path) != stage && Some(*path) != installed)
    }

    /// Recheck the current protection paths in the core without filesystem I/O.
    pub fn check_path_reservations(&self, protected: &[PathBuf]) -> Result<()> {
        if self
            .protected_candidates()
            .any(|path| protected.iter().any(|root| lexical_overlap(path, root)))
        {
            return Err(problem(
                Issue::Conflict,
                "operation overlaps a protected path",
            ));
        }
        Ok(())
    }

    /// Check the complete affected scope and filesystem aliases on the worker.
    pub fn check_protection(&self, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
        cancel.check()?;
        if protected.is_empty() {
            return Ok(());
        }
        let paths = self.protected_candidates().cloned().collect::<Vec<_>>();
        check_disjoint(&paths, protected, cancel)
    }
}

pub fn prepare_publication(
    job: &Job,
    verified: Verified,
    cancel: &Cancellation,
) -> Result<PreparedOperation> {
    prepare_publication_protected(job, verified, cancel, &[])
}

pub fn prepare_publication_protected(
    job: &Job,
    verified: Verified,
    cancel: &Cancellation,
    protected: &[PathBuf],
) -> Result<PreparedOperation> {
    cancel.check()?;
    let prepared = need_prepared(job)?;
    let artifact = verified.artifact;
    let (published, rename) = publication(job, verified)?;
    let mut intent = OperationIntent::new(job, OperationKind::Publish, prepared.limits);
    let mut info_files = Vec::new();
    let work = if let Some(rename) = rename {
        let from = Location::capture(rename.source_path.clone(), &rename.source)?;
        let to = Location::capture(published.path.clone(), &rename.destination)?;
        let file = rename.source.read(&rename.source_name)?;
        if Binding::of(&file)? != artifact {
            return Err(changed());
        }
        let evidence = Evidence::capture(&file, Some(prepared.tree.content_digest()))?;
        if let Some(old) = &rename.replacement {
            intent.kind = OperationKind::Replace;
            info_files = intent.add_retirements(&rename.destination, old, cancel)?;
        }
        intent.paths.push(to.path.clone());
        intent.paths.push(from.path.clone());
        intent.publication = Some(Publication {
            from,
            to: Some(to),
            evidence,
            published,
        });
        Work::Publish(Box::new(rename))
    } else {
        if !prepared.source_is_directory() {
            intent
                .paths
                .push(published.path.parent().ok_or_else(changed)?.into());
        }
        Work::Reference
    };
    intent.normalize_paths();
    intent.check_protection(protected, cancel)?;
    Ok(PreparedOperation {
        job: job.clone(),
        intent,
        work,
        info_files,
        protected: protected.to_vec(),
    })
}

pub fn prepare_retirement(
    job: &Job,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
) -> Result<PreparedOperation> {
    let prepared = prepare_trash(job, cancel, protected, roots)?;
    let mut intent = OperationIntent::new(job, OperationKind::Retire, need_prepared(job)?.limits);
    let location = Location::capture_path(prepared.installed_path.clone())?;
    let parent = location.open()?;
    let installed = parent.read(location.leaf()?)?;
    if crate::RootIdentity::from_file(&installed)? != prepared.installed_origin {
        return Err(changed());
    }
    let evidence = Evidence::capture(&installed, Some(prepared.installed_digest))?;
    intent.paths.push(location.path.clone());
    intent.installed = Some(Installed { location, evidence });
    let info_files = intent.add_retirements(&prepared.parent, &prepared.retirement, cancel)?;
    intent.normalize_paths();
    intent.check_protection(protected, cancel)?;
    Ok(PreparedOperation {
        job: job.clone(),
        intent,
        work: Work::Retire(Box::new(prepared)),
        info_files,
        protected: protected.to_vec(),
    })
}

pub fn execute_operation(
    value: AuthorizedOperation,
    before_change: impl Fn() -> Result<()>,
) -> OperationReport {
    execute_operation_with_progress(value, before_change, None)
}

pub fn execute_operation_with_progress(
    value: AuthorizedOperation,
    before_change: impl Fn() -> Result<()>,
    progress: Option<crate::ProgressSink>,
) -> OperationReport {
    let prepared = value.0;
    let intent = &prepared.intent;
    // Revocation can prevent the rename, but may never interrupt evidence collection.
    let cancel = Cancellation::default().with_progress(progress);
    let protection = intent.check_protection(&prepared.protected, &cancel);
    if matches!(prepared.work, Work::Reference) {
        let result = protection.and_then(|()| {
            before_change()?;
            // Reference only changes the database. Recheck the exact index on
            // the live worker using the original local mount handling.
            let verified = verify_for_publish(&prepared.job, &cancel)?;
            let (published, _) = publication(&prepared.job, verified)?;
            before_change()?;
            Ok(published)
        });
        let mut report = inspect_operation(intent, &cancel, &[]);
        match result {
            Ok(published) => report.outcome = OperationOutcome::Published(published),
            Err(error) => report.issue = Some(issue(&error)),
        }
        return report;
    }
    let inhibited = Cell::new(false);
    let authorize = || before_change().inspect_err(|_| inhibited.set(true));
    let result = protection.and_then(|()| match &prepared.work {
        Work::Reference => unreachable!(),
        Work::Publish(rename) => {
            apply_publication(intent, rename, &prepared.info_files, &authorize)
        }
        Work::Retire(batch) => apply_retirement(
            intent,
            &batch.parent,
            &batch.retirement,
            &prepared.info_files,
            &|| batch.check_installed(),
            &authorize,
        ),
    });
    let proof = match (&result, &prepared.work) {
        (Ok(()), Work::Publish(rename)) if intent.kind == OperationKind::Publish => {
            rename.live_payload.as_ref()
        }
        _ => None,
    };
    let mut report =
        inspect_operation_using(intent, &cancel, &prepared.protected, proof, &mut Dir::sync);
    match result.and_then(|()| authorize()) {
        Err(error) => {
            if proof.is_some() {
                report = inspect_operation(intent, &cancel, &prepared.protected);
            }
            report.issue = Some(issue(&error));
        }
        Ok(()) if proof.is_some_and(|proof| proof.changes.check().is_err()) => {
            report = inspect_operation(intent, &cancel, &prepared.protected);
        }
        Ok(()) => {}
    }
    if inhibited.get() && report.outcome != OperationOutcome::Unchanged {
        report.outcome = OperationOutcome::Review;
    }
    report
}

fn apply_publication(
    intent: &OperationIntent,
    rename: &Rename,
    info_files: &[File],
    before_change: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let publication = intent.publication.as_ref().ok_or_else(changed)?;
    before_change()?;
    rename.validate_initial()?;
    let destination = publication.to.as_ref().ok_or_else(changed)?;
    if let Some(old) = &rename.replacement {
        if intent.retirements.len() != 1 || intent.retirements[0].from != *destination {
            return Err(changed());
        }
        apply_retirement(
            intent,
            &rename.destination,
            old,
            info_files,
            &|| rename.check_move_fresh(),
            before_change,
        )?;
    }
    checkpoint()?;
    before_change()?;
    publication
        .evidence
        .check(&rename.source.read(&rename.source_name)?, false)?;
    publication.from.validate_handle(&rename.source)?;
    destination.validate_handle(&rename.destination)?;
    let destination_stamp = Stamp::of(&rename.destination.metadata()?);
    protect_name(
        &rename.destination,
        &rename.destination_name,
        false,
        &Cancellation::default(),
    )?;
    if Stamp::of(&rename.destination.metadata()?) != destination_stamp {
        return Err(problem(
            Issue::Conflict,
            "publication parent changed during name verification",
        ));
    }
    rename.check_move_fresh()?;
    before_change()?;
    rename.source.rename_noreplace(
        &rename.source_name,
        &rename.destination,
        &rename.destination_name,
    )?;
    checkpoint()?;
    rename.sync()?;
    Ok(())
}

fn apply_retirement(
    intent: &OperationIntent,
    parent: &Dir,
    retirement: &LiveRetirement,
    info_files: &[File],
    validate_dependency: &dyn Fn() -> Result<()>,
    before_change: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let trash = &retirement.trash;
    if retirement.parent != parent.identity()? || intent.retirements.len() != info_files.len() {
        return Err(changed());
    }
    for (action, file) in intent.retirements.iter().zip(info_files) {
        checkpoint()?;
        before_change()?;
        validate_dependency()?;
        trash.validate()?;
        action.from.validate_handle(parent)?;
        action.to.validate_handle(&trash.files)?;
        action.info.location.validate_handle(&trash.info)?;
        action.to.require_empty(&trash.files)?;
        action
            .evidence
            .check(&parent.read(action.from.leaf()?)?, false)?;
        before_change()?;
        if let Some(guard) = &retirement.guard {
            guard.check()?;
        }
        trash
            .info
            .link_unnamed_file(file, action.info.location.leaf()?)?;
        checkpoint()?;
        trash.info.sync()?;

        checkpoint()?;
        before_change()?;
        validate_dependency()?;
        action.from.validate_handle(parent)?;
        action.to.validate_handle(&trash.files)?;
        action.info.location.validate_handle(&trash.info)?;
        action
            .info
            .check(trash.info.read(action.info.location.leaf()?)?)?;
        action
            .evidence
            .check(&parent.read(action.from.leaf()?)?, false)?;
        before_change()?;
        if let Some(guard) = &retirement.guard {
            guard.check()?;
        }
        parent.rename_noreplace(action.from.leaf()?, &trash.files, action.to.leaf()?)?;
        checkpoint()?;
        parent.sync()?;
        trash.files.sync()?;
    }
    validate_dependency()?;
    before_change()?;
    Ok(())
}

fn checkpoint() -> Result<()> {
    #[cfg(test)]
    super::tests::checkpoint()?;
    Ok(())
}

#[derive(Clone, Copy)]
struct RetiredState {
    original: LocationState,
    trash: LocationState,
    info: LocationState,
}

impl RetiredState {
    fn done(self, replaced: bool) -> bool {
        self.trash == LocationState::Expected
            && self.info == LocationState::Expected
            && (replaced || self.original == LocationState::Missing)
    }

    fn untouched(self) -> bool {
        self.original == LocationState::Expected
            && self.trash == LocationState::Missing
            && self.info == LocationState::Missing
    }

    fn restorable(self) -> bool {
        matches!(
            (self.original, self.trash, self.info),
            (
                LocationState::Missing,
                LocationState::Expected,
                LocationState::Expected
            ) | (
                LocationState::Expected,
                LocationState::Missing,
                LocationState::Expected | LocationState::Missing,
            )
        )
    }
}

pub fn inspect_operation(
    intent: &OperationIntent,
    cancel: &Cancellation,
    protected: &[PathBuf],
) -> OperationReport {
    inspect_operation_with_sync(intent, cancel, protected, Dir::sync)
}

pub(super) fn inspect_operation_with_sync(
    intent: &OperationIntent,
    cancel: &Cancellation,
    protected: &[PathBuf],
    mut sync: impl FnMut(&Dir) -> std::io::Result<()>,
) -> OperationReport {
    inspect_operation_using(intent, cancel, protected, None, &mut sync)
}

fn inspect_operation_using(
    intent: &OperationIntent,
    cancel: &Cancellation,
    protected: &[PathBuf],
    proof: Option<&LivePayload>,
    sync: &mut impl FnMut(&Dir) -> std::io::Result<()>,
) -> OperationReport {
    if intent.plan.mode == ImportMode::Reference {
        // Startup cannot prove the old index is still current. No rename could
        // have happened, so release the intent and require a live retry.
        return OperationReport {
            intent: intent.clone(),
            issue: None,
            locations: Vec::new(),
            outcome: OperationOutcome::Unchanged,
            can_restore: false,
        };
    }
    let initial = inspect_evidence(intent, cancel, ContentCheck::Skip).outcome;
    let needs_sync = matches!(
        initial,
        OperationOutcome::Published(_) | OperationOutcome::Retired(_) | OperationOutcome::Restored
    );
    let protection = intent.check_protection(protected, cancel);
    let durable = if needs_sync && protection.is_ok() {
        // A restart may occur before either directory is synced. Complete all
        // slow syncs before collecting the final content proof.
        cancel
            .check()
            .and_then(|()| sync_observed_parents(intent, &mut *sync))
    } else {
        Ok(())
    };
    let guarded = protection.and(durable).and_then(|()| {
        if needs_sync {
            intent.check_protection(protected, cancel)
        } else {
            Ok(())
        }
    });
    let proof =
        proof.filter(|_| guarded.is_ok() && matches!(initial, OperationOutcome::Published(_)));
    let mut report = inspect_evidence(
        intent,
        cancel,
        proof.map_or(ContentCheck::Read, ContentCheck::Live),
    );
    let stable = report.outcome == initial
        && (!needs_sync || inspect_evidence(intent, cancel, ContentCheck::Skip).outcome == initial);
    if proof.is_some_and(|proof| !stable || proof.changes.check().is_err()) {
        // Any doubt about the live proof returns to the full recovery checks.
        return inspect_operation_using(intent, cancel, protected, None, sync);
    }
    if let Err(error) = guarded {
        report.outcome = OperationOutcome::Review;
        report.can_restore = false;
        report.issue = Some(issue(&error));
    } else if !stable {
        report.outcome = OperationOutcome::Review;
        report.can_restore = false;
        report.issue = Some(Issue::SourceChanged);
    } else if report.outcome == OperationOutcome::Review {
        report.issue = Some(Issue::Review);
    }
    report
}

fn inspect_evidence(
    intent: &OperationIntent,
    cancel: &Cancellation,
    content: ContentCheck<'_>,
) -> OperationReport {
    let mut report = OperationReport {
        intent: intent.clone(),
        issue: None,
        locations: Vec::new(),
        outcome: OperationOutcome::Review,
        can_restore: false,
    };
    let mut observed = |at: &Location, state| {
        report.locations.push(LocationReport {
            path: at.path.clone(),
            state,
        });
        state
    };
    let other_content = match content {
        ContentCheck::Live(_) => ContentCheck::Read,
        other => other,
    };
    let published = intent.publication.as_ref().map(|publication| {
        let from = observed(
            &publication.from,
            publication.evidence.observe(
                &publication.from,
                intent.limits,
                cancel,
                false,
                other_content,
            ),
        );
        let to = publication.to.as_ref().map(|at| {
            observed(
                at,
                publication
                    .evidence
                    .observe(at, intent.limits, cancel, true, content),
            )
        });
        (from, to)
    });
    let retirements: Vec<_> = intent
        .retirements
        .iter()
        .map(|retirement| RetiredState {
            original: observed(
                &retirement.from,
                retirement.evidence.observe(
                    &retirement.from,
                    intent.limits,
                    cancel,
                    intent.restoring(),
                    other_content,
                ),
            ),
            trash: observed(
                &retirement.to,
                retirement.evidence.observe(
                    &retirement.to,
                    intent.limits,
                    cancel,
                    true,
                    other_content,
                ),
            ),
            info: observed(&retirement.info.location, retirement.info.observe()),
        })
        .collect();
    let installed = intent.installed.as_ref().is_none_or(|installed| {
        observed(
            &installed.location,
            installed.evidence.observe(
                &installed.location,
                intent.limits,
                cancel,
                false,
                other_content,
            ),
        ) == LocationState::Expected
    });

    let original_intact = published.is_none_or(|(from, _)| from == LocationState::Expected);
    let published_in_place = matches!(
        published,
        Some((LocationState::Missing, Some(LocationState::Expected)))
    );
    let no_changes = original_intact
        && retirements.iter().all(|retired| retired.untouched())
        && match (intent.kind, published) {
            (OperationKind::Publish, Some((_, Some(state)))) => state == LocationState::Missing,
            (OperationKind::Replace, Some((_, Some(_)))) | (OperationKind::Retire, None) => true,
            _ => false,
        };
    report.can_restore = !retirements.is_empty()
        && original_intact
        && !published_in_place
        && retirements.iter().all(|retired| retired.restorable())
        && (intent.restoring() || !no_changes);

    report.outcome = if no_changes && intent.restoring() {
        OperationOutcome::Restored
    } else if intent.restoring() {
        OperationOutcome::Review
    } else if let Some(publication) = &intent.publication {
        if published_in_place
            && retirements
                .iter()
                .all(|retired| retired.done(intent.kind == OperationKind::Replace))
        {
            OperationOutcome::Published(publication.published.clone())
        } else if no_changes {
            OperationOutcome::Unchanged
        } else {
            OperationOutcome::Review
        }
    } else if installed
        && !retirements.is_empty()
        && retirements.iter().all(|retired| retired.done(false))
    {
        OperationOutcome::Retired(intent.retirements[0].to.path.parent().unwrap().into())
    } else if no_changes {
        OperationOutcome::Unchanged
    } else {
        OperationOutcome::Review
    };
    report
}

fn sync_observed_parents(
    intent: &OperationIntent,
    mut sync: impl FnMut(&Dir) -> std::io::Result<()>,
) -> Result<()> {
    let publication_names = intent
        .publication
        .iter()
        .flat_map(|publication| [&publication.from].into_iter().chain(publication.to.iter()));
    let retirement_names = intent
        .retirements
        .iter()
        .flat_map(|retirement| [&retirement.from, &retirement.to, &retirement.info.location]);
    let mut synced = HashSet::new();
    for location in publication_names.chain(retirement_names) {
        if synced.insert(location.path.parent().ok_or_else(changed)?) {
            sync(&location.open()?)?;
        }
    }
    Ok(())
}

pub fn prepare_restore(
    intent: &OperationIntent,
    cancel: &Cancellation,
    protected: &[PathBuf],
    roots: &MoveRoots,
) -> Result<PreparedRestore> {
    if !inspect_operation(intent, cancel, protected).can_restore() {
        return Err(problem(
            Issue::Review,
            "original locations or trash evidence need review",
        ));
    }
    for action in &intent.retirements {
        cancel.check()?;
        restore_locations(action, roots)?;
    }
    Ok(PreparedRestore {
        intent: intent.clone(),
        roots: roots.clone(),
        protected: protected.to_vec(),
    })
}

fn restore_locations(action: &Retirement, roots: &MoveRoots) -> Result<(Dir, Dir, Dir)> {
    let home_trash = trash_path(roots.home_for(&action.from.path)?);
    if action.to.path.parent() != Some(home_trash.join("files").as_path())
        || action.info.location.path.parent() != Some(home_trash.join("info").as_path())
    {
        return Err(changed());
    }
    let original = action.from.open()?;
    let trash = action.to.open()?;
    let info = action.info.location.open()?;
    roots.check_parent(&action.from.path, &original)?;
    same_mount(&original, &trash)?;
    same_mount(&original, &info)?;
    owned(&trash.metadata()?)?;
    owned(&info.metadata()?)?;
    Ok((original, trash, info))
}

pub fn execute_restore(
    value: AuthorizedRestore,
    before_change: impl Fn() -> Result<()>,
) -> OperationReport {
    let prepared = value.0;
    let intent = &prepared.intent;
    let cancel = Cancellation::default();
    let result = apply_restore(&prepared, &cancel, &before_change);
    let mut report = inspect_operation(intent, &cancel, &prepared.protected);
    if let Err(error) = result {
        report.issue = Some(issue(&error));
    }
    report
}

fn apply_restore(
    prepared: &PreparedRestore,
    cancel: &Cancellation,
    before_change: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let intent = &prepared.intent;
    if !inspect_operation(intent, cancel, &prepared.protected).can_restore() {
        return Err(problem(
            Issue::Review,
            "restore conditions changed after confirmation",
        ));
    }
    before_change()?;
    for action in intent.retirements.iter().rev() {
        let (original, trash, info) = restore_locations(action, &prepared.roots)?;
        if let Some(file) = action.to.read(&trash)? {
            action.evidence.check(&file, true)?;
            action.from.require_empty(&original)?;
            action
                .info
                .check(info.read(action.info.location.leaf()?)?)?;
            let metadata = file.metadata()?;
            owned(&metadata)?;
            let snapshot = Stamp::of(&metadata);
            let guard = if metadata.is_dir() {
                let directory = Dir::from_file(file)?;
                let tree = scan_dir(&directory, intent.limits, cancel)?;
                action.evidence.check_digest(tree.content_digest())?;
                Some(DirectoryGuard::verify(
                    &action.to.path,
                    &directory,
                    snapshot,
                    &tree,
                    cancel,
                )?)
            } else {
                action
                    .evidence
                    .check_file_digest(file, intent.limits, cancel)?;
                check_files(&[metadata], cancel)?;
                None
            };
            checkpoint()?;
            before_change()?;
            action.from.validate_handle(&original)?;
            action.to.validate_handle(&trash)?;
            action.info.location.validate_handle(&info)?;
            action
                .info
                .check(info.read(action.info.location.leaf()?)?)?;
            before_change()?;
            let current = trash.read(action.to.leaf()?)?;
            action.evidence.check(&current, true)?;
            if Stamp::of(&current.metadata()?) != snapshot {
                return Err(changed());
            }
            if let Some(guard) = &guard {
                guard.check()?;
            }
            trash.rename_noreplace(action.to.leaf()?, &original, action.from.leaf()?)?;
            checkpoint()?;
            original.sync()?;
            trash.sync()?;
        }
        if action.info.location.read(&info)?.is_some() {
            checkpoint()?;
            before_change()?;
            action.from.validate_handle(&original)?;
            action.to.validate_handle(&trash)?;
            action.info.location.validate_handle(&info)?;
            action.to.require_empty(&trash)?;
            action
                .evidence
                .check(&original.read(action.from.leaf()?)?, true)?;
            action
                .info
                .check(info.read(action.info.location.leaf()?)?)?;
            info.unlink(action.info.location.leaf()?, false)?;
            checkpoint()?;
            info.sync()?;
        }
    }
    Ok(())
}
