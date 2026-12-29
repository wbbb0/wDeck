use crate::icons::Rejection;
use crate::local_worker::{self, LocalBackend, ReadKind};
use crate::model::{PeInspection, Slot, Task};
use anyhow::{anyhow, ensure, Result};
use crossbeam_channel::Sender;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wdeck_metadata::network_route;
use wdeck_metadata::{
    ApprovedQuery, CachedImage, ImageCandidate, MetadataError, ReleasePage, VndbClient, WorkPage,
    WorkerResponse,
};
use wdeck_storage::fs::Stamp;
use wdeck_storage::{
    self as storage, Cancellation, ImportPlan, Issue, Job, Prepared, Progress, RarBackend,
    RootIdentity, SessionPassword, WorkOptions,
};

pub struct WorkerEvent {
    pub(crate) key: String,
    pub(crate) completion: Completion,
}

pub(crate) enum Work {
    Create(ImportPlan, Option<storage::SourceKind>),
    Prepare(Job, Vec<Arc<SessionPassword>>),
    Recheck(Box<Job>, Box<Prepared>, u8),
    Promote(Box<crate::submission::Promotion>),
    Verify(Job),
    SuggestFolder(Job, String),
    Replace(Job, Box<storage::Replacement>),
    Trash(Job),
    Recover(Job),
    Abandon(Job),
    Cleanup(Job),
    Commit(Box<storage::AuthorizedOperation>, Vec<PathBuf>, bool),
    Inspect(storage::OperationIntent),
    PrepareRestore(storage::OperationIntent),
    Restore(Box<storage::AuthorizedRestore>, Vec<PathBuf>),
}

/// A private copy can finish under an old reservation snapshot. Only an
/// up-to-date check may release its result to the editor. All destructive
/// work and in-place scans keep their original strict invalidation policy.
pub(super) struct Active {
    pub key: String,
    pub cancel: Cancellation,
    pub epoch: u64,
    pub staging_pass: Option<u8>,
    pub preferred: crate::icons::Preferred,
}

impl Active {
    pub fn new(key: String, work: &Work, epoch: u64) -> Self {
        let staging_pass = match work {
            Work::Prepare(job, _)
                if matches!(
                    job.plan.mode,
                    storage::ImportMode::Copy | storage::ImportMode::ExtractRar
                ) =>
            {
                Some(0)
            }
            Work::Recheck(_, _, pass) => Some(*pass),
            _ => None,
        };
        Self {
            key,
            cancel: Cancellation::default(),
            epoch,
            staging_pass,
            preferred: Default::default(),
        }
    }
    pub fn live(&self, key: &str, epoch: u64) -> bool {
        self.key == key
            && !self.cancel.is_cancelled()
            && (self.epoch == epoch || self.staging_pass == Some(0))
    }
}

pub(crate) enum Completion {
    Preview(u64, u64, Option<storage::ImportPreview>),
    Progress(Cancellation, Progress),
    Candidates(crate::discovery::Origin, crate::discovery::Batch),
    RemotePlan(Cancellation, u64, [u8; 32]),
    DiscoveryDone(Cancellation),
    // None retires all previews from a failed extraction before another pass.
    Entry(Cancellation, u64, Option<Arc<storage::EntryPreview>>),
    Create(ImportPlan, Result<storage::PreparedJobCreation>),
    Prepare(Box<Job>, Vec<Arc<SessionPassword>>, Result<Box<Prepared>>),
    Publication(Result<Box<storage::PreparedOperation>>),
    Replacement(Box<storage::Replacement>),
    SuggestedFolder(Option<String>),
    Retirement(Result<Box<storage::PreparedOperation>>),
    Recover(Box<Job>, Result<Box<storage::LegacyRecovery>>),
    Abandon(Result<Box<storage::AbandonProof>>),
    Operation(Box<storage::OperationReport>),
    RestorePrepared(Result<Box<storage::PreparedRestore>>),
    Cleanup(Box<Job>, Result<()>),
    Metadata(u64, Result<Metadata>),
    Submission(u64, Result<Box<crate::submission::Saved>>),
    DiscardedArt(uuid::Uuid, bool),
    Promoted(
        u64,
        Option<u64>,
        Result<(wdeck_protocol::Artwork, Vec<Stamp>)>,
    ),
}

pub(crate) enum Action {
    Lookup(ApprovedQuery, u16),
    Releases(String, u16),
    Local(Slot, PathBuf, PathBuf),
    Vndb(Slot, ImageCandidate, bool, PathBuf),
    Pe(
        EntrySource,
        Option<PeInspection>,
        Option<Arc<Rejection>>,
        Cancellation,
    ),
    Nup(EntrySource, Option<PathBuf>),
    Icon(EntrySource, Stamp, String, u16, u16, PathBuf, Cancellation),
}

#[derive(Clone)]
pub(crate) enum EntrySource {
    Early(Arc<crate::icons::Early>),
    Copied(Arc<storage::EntryPreview>),
    Prepared(Arc<Job>, PathBuf),
    Installed {
        root: PathBuf,
        origin: RootIdentity,
        entry: PathBuf,
    },
}

impl EntrySource {
    pub fn for_task(task: &Task) -> Option<Self> {
        if task.can_inspect_pe() && task.pe.is_some() {
            if let Some(early) = &task.icons.early {
                return early.current().then(|| Self::Early(early.clone()));
            }
        }
        Self::for_entry(task, false)
    }

    pub fn for_entry(task: &Task, package: bool) -> Option<Self> {
        if !package && !task.can_inspect_pe() {
            return None;
        }
        if let Some(existing) = &task.existing {
            return Some(Self::Installed {
                root: existing.root.clone(),
                origin: existing.origin.clone()?,
                entry: existing.entry.clone(),
            });
        }
        if task.editing_during_prepare() {
            return task.copied_entry().cloned().map(Self::Copied);
        }
        Some(Self::Prepared(task.prepared.clone()?, task.entry.clone()?))
    }

    fn open(&self) -> Result<File> {
        match self {
            Self::Early(early) => return early.open(),
            Self::Copied(entry) => entry.open(),
            Self::Installed {
                root,
                origin,
                entry,
            } => storage::open_installed_entry(root, origin, &root.join(entry)),
            Self::Prepared(job, entry) => storage::open_preview(job, entry),
        }
        .map_err(|_| MetadataError::LocalFileUnavailable.into())
    }

    fn read(
        &self,
        backend: Option<&LocalBackend>,
        kind: ReadKind,
        cache: Option<&Path>,
        expected: Option<(Stamp, &Cancellation)>,
    ) -> Result<(WorkerResponse, Stamp)> {
        if let Some((_, cancel)) = expected {
            cancel.check()?;
        }
        let file = self.open()?;
        let stamp = Stamp::of(&file.metadata()?);
        ensure!(
            expected.is_none_or(|(expected, _)| stamp == expected),
            MetadataError::LocalFileUnavailable
        );
        let check = file.try_clone()?;
        let response = local_worker::read_cancellable(
            backend,
            file,
            kind,
            cache,
            expected.map(|(_, cancel)| cancel),
        )?;
        ensure!(
            Stamp::of(&check.metadata()?) == stamp && Stamp::of(&self.open()?.metadata()?) == stamp,
            MetadataError::LocalFileUnavailable
        );
        Ok((response, stamp))
    }
}

pub(crate) enum Metadata {
    Committed(Vec<String>),
    Works(u16, WorkPage),
    Releases(u16, ReleasePage),
    Artwork(Slot, CachedImage),
    Pe(PeInspection),
    Rejected(Arc<Rejection>),
    Nup(wdeck_metadata::NupEvidence),
}

pub(super) type ProtectionProbe = fn() -> Result<Vec<PathBuf>>;

/// Admit milestones even when a fast resume finishes inside one reporting
/// interval. Changes to individual files or positive byte counts stay throttled.
fn progress_due(last: Option<(Progress, Instant)>, next: Progress, now: Instant) -> bool {
    let Some((prev, sent)) = last else {
        return true;
    };
    if prev.phase != next.phase || now.duration_since(sent) >= Duration::from_millis(250) {
        return true;
    }
    match (prev.download, next.download) {
        (Some(a), Some(b)) => {
            a.completed != b.completed
                || (a.retained == 0) != (b.retained == 0)
                || a.restarted.is_none() && b.restarted.is_some()
        }
        (a, b) => a.is_some() != b.is_some(),
    }
}

pub(crate) fn dispatch(
    send: Sender<WorkerEvent>,
    key: String,
    work: Work,
    rar: Option<RarBackend>,
    cancel: Cancellation,
    protected: Vec<PathBuf>,
    sources: (
        storage::MoveRoots,
        Option<crate::network::Download>,
        Option<ProtectionProbe>,
        crate::icons::Preferred,
        Option<crate::submission::SelectionFiles>,
    ),
) {
    let (move_roots, mut download, probe, preferred, selected) = sources;
    std::thread::spawn(move || {
        let protected = if let Some(read) = probe.filter(|_| {
            matches!(
                work,
                Work::Verify(_) | Work::Replace(..) | Work::Trash(_) | Work::PrepareRestore(_)
            )
        }) {
            match read() {
                Ok(extra) => {
                    let mut protected = protected;
                    protected.extend(extra);
                    protected
                }
                Err(error) => {
                    let completion = match work {
                        Work::Trash(_) => Completion::Retirement(Err(error)),
                        Work::PrepareRestore(_) => Completion::RestorePrepared(Err(error)),
                        _ => Completion::Publication(Err(error)),
                    };
                    let _ = send.send(WorkerEvent { key, completion });
                    return;
                }
            }
        } else {
            protected
        };
        let sender = send.clone();
        let progress_key = key.clone();
        let token = cancel.clone();
        let last = Mutex::new(None);
        let latest_download = Arc::new(Mutex::new(None));
        let report = latest_download.clone();
        let token_end = cancel.clone();
        let progress: storage::ProgressSink = Arc::new(move |progress: Progress| {
            if progress.download.is_some() {
                if let Ok(mut latest) = report.lock() {
                    *latest = Some(progress);
                }
            }
            if let Ok(mut last) = last.lock() {
                let now = Instant::now();
                if progress_due(*last, progress, now) {
                    *last = Some((progress, now));
                    let _ = sender.send(WorkerEvent {
                        key: progress_key.clone(),
                        completion: Completion::Progress(token.clone(), progress),
                    });
                }
            }
        });
        let cancel = cancel.with_progress(Some(progress.clone()));
        let last_check = std::cell::Cell::<Option<Instant>>::new(None);
        let recheck = |paths: &[PathBuf], batch: bool| -> Result<()> {
            cancel.check()?;
            if let Some(read) = probe {
                if batch
                    && last_check
                        .get()
                        .is_some_and(|time| time.elapsed() < Duration::from_millis(15))
                {
                    return Ok(());
                }
                let roots = read()?;
                anyhow::ensure!(
                    roots
                        .iter()
                        .filter(|path| !protected.contains(path))
                        .all(|root| {
                            paths
                                .iter()
                                .all(|path| !storage::lexical_overlap(path, root))
                        }),
                    "source protection changed"
                );
                if batch {
                    last_check.set(Some(Instant::now()));
                }
            }
            Ok(())
        };
        let check_selection =
            |job: &Job| selected.as_ref().map_or(Ok(()), |files| files.check(job));
        let completion = match work {
            Work::Create(plan, expected) => {
                let result = if download.is_some() {
                    Ok(())
                } else {
                    storage::source_scope_with_kind(&plan, expected)
                        .and_then(|source| storage::check_disjoint(&[source], &protected, &cancel))
                }
                .and_then(|()| {
                    let roots = (plan.mode == storage::ImportMode::Move).then_some(&move_roots);
                    storage::prepare_job_creation_with_source_kind(plan.clone(), roots, expected)
                });
                Completion::Create(plan, result)
            }
            Work::Prepare(job, passwords) => {
                let mut report_entry = crate::discovery::Reporter::new(
                    send.clone(),
                    key.clone(),
                    token_end.clone(),
                    Some(job.generation),
                );
                let mut options = WorkOptions {
                    rar,
                    progress: Some(progress),
                    ..WorkOptions::default()
                };
                if matches!(
                    job.plan.mode,
                    storage::ImportMode::Copy | storage::ImportMode::ExtractRar
                ) {
                    let sender = send.clone();
                    let target = crate::task_key(job.id);
                    let generation = job.generation;
                    let token = token_end.clone();
                    let emit = move |entry| {
                        let _ = sender.send(WorkerEvent {
                            key: target.clone(),
                            completion: Completion::Entry(token.clone(), generation, entry),
                        });
                    };
                    if job.plan.mode == storage::ImportMode::ExtractRar {
                        let reset = emit.clone();
                        options.on_entry_reset = Some(Arc::new(move || reset(None)));
                    }
                    let count = std::sync::atomic::AtomicUsize::new(0);
                    let selected = preferred.clone();
                    let reserved = std::sync::atomic::AtomicBool::new(false);
                    options.on_entry = Some(Arc::new(move |entry| {
                        // Bound queued handles across all attempts, including cached passwords.
                        if count.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            < storage::ENTRY_PREVIEW_LIMIT
                            || selected.selected(&entry.candidate.path)
                                && !reserved.swap(true, std::sync::atomic::Ordering::Relaxed)
                        {
                            emit(Some(Arc::new(entry)));
                        }
                    }));
                }
                if download.is_some() {
                    options.limits.keep_free_bytes = 256 * 1024 * 1024;
                }
                let mut attempts = passwords.iter().cloned();
                options.password = attempts.next();
                let result = loop {
                    let result = job
                        .check_roots(&protected, &cancel, download.is_some())
                        .and_then(|()| {
                            if let Some(download) = &mut download {
                                download.prepare(
                                    &job,
                                    &options,
                                    &cancel,
                                    &protected,
                                    &mut report_entry,
                                    &preferred,
                                )
                            } else if job.plan.mode == storage::ImportMode::Move {
                                storage::prepare_move(
                                    &job,
                                    &options,
                                    &cancel,
                                    &protected,
                                    &move_roots,
                                )
                            } else {
                                storage::prepare_protected(&job, &options, &cancel, &protected)
                            }
                        });
                    if result.as_ref().err().is_some_and(|error| {
                        matches!(
                            storage::issue(error),
                            Issue::NeedPassword | Issue::BadPassword
                        )
                    }) {
                        if let Some(password) = attempts.next() {
                            options.password = Some(password);
                            continue;
                        }
                    }
                    break result;
                };
                if result.is_err() {
                    if let Some(progress) = latest_download.lock().ok().and_then(|latest| *latest) {
                        let _ = send.send(WorkerEvent {
                            key: key.clone(),
                            completion: Completion::Progress(token_end.clone(), progress),
                        });
                    }
                }
                Completion::Prepare(Box::new(job), passwords, result.map(Box::new))
            }
            Work::Recheck(job, prepared, _) => {
                let result = prepared
                    .recheck_staging(&job, &protected, &cancel)
                    .map(|()| prepared);
                Completion::Prepare(job, Vec::new(), result)
            }
            Work::SuggestFolder(job, original) => Completion::SuggestedFolder(
                storage::suggest_game_folder(&job, &original, &protected, &cancel)
                    .ok()
                    .flatten(),
            ),
            Work::Promote(batch) => batch.run(&cancel),
            Work::Verify(job) => {
                let result = job
                    .check_roots(&protected, &cancel, download.is_some())
                    .and_then(|()| storage::check_job_library(&job, &protected, &cancel))
                    .and_then(|()| check_selection(&job))
                    .and_then(|()| {
                        if job.plan.mode == storage::ImportMode::Move {
                            storage::verify_move_for_publish(&job, &cancel, &protected, &move_roots)
                        } else {
                            storage::verify_for_publish(&job, &cancel)
                        }
                    });
                // A category is shared by many games. Never offer a whole-tree
                // replacement for a classified import or directory transfer.
                if job.plan.mode != storage::ImportMode::Move
                    && job
                        .plan
                        .destination
                        .as_ref()
                        .is_some_and(|d| d.components().count() != 2)
                    && result
                        .as_ref()
                        .is_err_and(|error| storage::issue(error) == Issue::Conflict)
                {
                    if let Ok(approval) =
                        storage::replacement_candidate(&job, &cancel, &protected, &move_roots)
                    {
                        Completion::Replacement(Box::new(approval))
                    } else {
                        Completion::Publication(
                            result
                                .and_then(|verified| {
                                    storage::prepare_publication_protected(
                                        &job, verified, &cancel, &protected,
                                    )
                                })
                                .map(Box::new),
                        )
                    }
                } else {
                    Completion::Publication(
                        result
                            .and_then(|verified| {
                                storage::prepare_publication_protected(
                                    &job, verified, &cancel, &protected,
                                )
                            })
                            .map(Box::new),
                    )
                }
            }
            Work::Replace(job, approval) => {
                let result = job
                    .check_roots(&protected, &cancel, download.is_some())
                    .and_then(|()| storage::check_job_library(&job, &protected, &cancel))
                    .and_then(|()| check_selection(&job))
                    .and_then(|()| {
                        storage::verify_replacement(
                            &job,
                            &cancel,
                            &protected,
                            &move_roots,
                            &approval,
                        )
                    });
                Completion::Publication(
                    result
                        .and_then(|verified| {
                            storage::prepare_publication_protected(
                                &job, verified, &cancel, &protected,
                            )
                        })
                        .map(Box::new),
                )
            }
            Work::Trash(job) => Completion::Retirement(
                storage::prepare_retirement(&job, &cancel, &protected, &move_roots).map(Box::new),
            ),
            Work::Recover(job) => {
                let checks = job
                    .check_roots(&protected, &cancel, download.is_some())
                    .and_then(|()| storage::check_job_library(&job, &protected, &cancel));
                let result = checks.and_then(|()| storage::check_legacy_recovery(&job, &cancel));
                Completion::Recover(Box::new(job), result.map(Box::new))
            }
            Work::Abandon(job) => {
                Completion::Abandon(storage::check_abandon_unmoved(&job).map(Box::new))
            }
            Work::Cleanup(job) => {
                let result = storage::cleanup_protected(&job, &protected, &cancel);
                Completion::Cleanup(Box::new(job), result)
            }
            Work::Commit(value, paths, retire) => {
                Completion::Operation(Box::new(storage::execute_operation_with_progress(
                    *value,
                    || recheck(&paths, retire),
                    Some(progress),
                )))
            }
            Work::Inspect(intent) => Completion::Operation(Box::new(storage::inspect_operation(
                &intent, &cancel, &protected,
            ))),
            Work::PrepareRestore(intent) => Completion::RestorePrepared(
                storage::prepare_restore(&intent, &cancel, &protected, &move_roots).map(Box::new),
            ),
            Work::Restore(value, paths) => {
                Completion::Operation(Box::new(storage::execute_restore(*value, || {
                    recheck(&paths, true)
                })))
            }
        };
        let _ = send.send(WorkerEvent { key, completion });
    });
}

pub(crate) fn dispatch_metadata(
    send: Sender<WorkerEvent>,
    key: String,
    token: u64,
    action: Action,
    backend: Option<LocalBackend>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("wdeck-metadata".into())
        .spawn(move || {
            let result = metadata(action, backend.as_ref());
            let _ = send.send(WorkerEvent {
                key,
                completion: Completion::Metadata(token, result),
            });
        })
        .map(drop)
}

fn metadata(action: Action, backend: Option<&LocalBackend>) -> Result<Metadata> {
    Ok(match action {
        Action::Lookup(query, page) => Metadata::Works(
            page,
            VndbClient::with_route(network_route()?).lookup_page(&query, page)?,
        ),
        Action::Releases(work, page) => Metadata::Releases(
            page,
            VndbClient::with_route(network_route()?).releases(&work, page)?,
        ),
        Action::Local(slot, path, cache) => {
            let (parent, name) = storage::fs::Dir::follow_parent(&path)?;
            let file = parent.read_at(&name, true)?;
            image(
                slot,
                local_worker::read(backend, file, ReadKind::Image, Some(&cache))?,
            )?
        }
        Action::Vndb(slot, candidate, reveal, cache) => image(
            slot,
            local_worker::remote(backend, candidate, reveal, &cache, network_route()?)?,
        )?,
        Action::Nup(source, cache) => {
            let (response, _) = source.read(backend, ReadKind::Nup, cache.as_deref(), None)?;
            match response {
                WorkerResponse::Nup { evidence } => Metadata::Nup(evidence),
                WorkerResponse::Error { error } => return Err(error.into()),
                _ => return Err(anyhow!("unexpected local metadata response")),
            }
        }
        Action::Pe(source, previous, rejected, cancel) => {
            cancel.check()?;
            let file = source.open()?;
            cancel.check()?;
            let stamp = Stamp::of(&file.metadata()?);
            let result = if let Some(old) = rejected.filter(|r| r.binding.matches_file(&file)) {
                Metadata::Rejected(old)
            } else if let Some(old) = previous.filter(|old| old.evidence.matches_file(&file)) {
                Metadata::Pe(PeInspection {
                    evidence: old.evidence,
                    stamp,
                })
            } else {
                cancel.check()?;
                let response = local_worker::read_cancellable(
                    backend,
                    file.try_clone()?,
                    ReadKind::Pe,
                    None,
                    Some(&cancel),
                );
                match response {
                    Ok(WorkerResponse::Pe { evidence }) => Metadata::Pe(PeInspection {
                        evidence: Arc::new(evidence),
                        stamp,
                    }),
                    Ok(WorkerResponse::PeRejected { error, binding })
                        if matches!(
                            error,
                            MetadataError::InvalidPe | MetadataError::PeLimit(_)
                        ) =>
                    {
                        Metadata::Rejected(Arc::new(Rejection { error, binding }))
                    }
                    Ok(
                        WorkerResponse::Error { error } | WorkerResponse::PeRejected { error, .. },
                    ) => return Err(error.into()),
                    Err(error) => return Err(error),
                    _ => return Err(anyhow!("unexpected local metadata response")),
                }
            };
            ensure!(
                Stamp::of(&file.metadata()?) == stamp
                    && Stamp::of(&source.open()?.metadata()?) == stamp,
                MetadataError::LocalFileUnavailable
            );
            result
        }
        Action::Icon(source, stamp, group, language, frame, cache, cancel) => image(
            Slot::Icon,
            source
                .read(
                    backend,
                    ReadKind::Icon {
                        group,
                        language,
                        frame,
                    },
                    Some(&cache),
                    Some((stamp, &cancel)),
                )?
                .0,
        )?,
    })
}

fn image(slot: Slot, response: WorkerResponse) -> Result<Metadata> {
    match response {
        WorkerResponse::Image { image } => Ok(Metadata::Artwork(slot, image)),
        WorkerResponse::Error { error } => Err(error.into()),
        _ => Err(anyhow!("unexpected local image response")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_reuse_and_seal_do_not_wait_for_the_progress_interval() {
        let now = Instant::now();
        let next = |retained, restarted, completed| Progress {
            phase: storage::WorkPhase::Copy,
            total: Some(4096),
            bytes: retained,
            entries: 0,
            download: Some(storage::DownloadProgress {
                retained,
                restarted,
                completed,
                ..Default::default()
            }),
        };
        let start = next(0, None, false);
        let resumed = next(512, None, false);
        let more = next(1024, None, false);
        let reread = next(1024, Some(storage::Reread::Local), false);
        let failed = next(0, Some(storage::Reread::Source), false);
        let sealed = next(0, None, true);
        let due = |old, p| progress_due(Some((old, now)), p, now);
        assert!(progress_due(None, start, now));
        assert!(due(start, resumed));
        assert!(!due(resumed, more));
        assert!(due(resumed, reread));
        assert!(!due(reread, reread));
        assert!(due(reread, failed));
        assert!(due(start, sealed));
        assert!(!due(sealed, sealed));
        assert!(progress_due(
            Some((resumed, now)),
            more,
            now + Duration::from_millis(250)
        ));
    }
}
