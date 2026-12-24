use crate::local_worker::{self, LocalBackend, ReadKind};
use crate::model::{PeInspection, Slot, Task};
use anyhow::{anyhow, ensure, Result};
use crossbeam_channel::Sender;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wdeck_metadata::{
    ApprovedQuery, CachedImage, ImageCandidate, MetadataError, ReleasePage, VndbClient,
    WorkCandidate, WorkerResponse,
};
use wdeck_storage::fs::Stamp;
use wdeck_storage::{
    self as storage, Cancellation, Issue, Job, Prepared, Progress, RarBackend, RecoveryCheck,
    RootIdentity, SessionPassword, Verified, WorkOptions,
};

pub struct WorkerEvent {
    pub(crate) key: String,
    pub(crate) completion: Completion,
}

pub(crate) enum Work {
    Prepare(Job, Vec<Arc<SessionPassword>>),
    Verify(Job),
    Replace(Job, Box<storage::Replacement>),
    Trash(Job),
    Recover(Job),
    Cleanup(Job),
}

pub(crate) enum Completion {
    Progress(Progress),
    Prepare(Box<Job>, Vec<Arc<SessionPassword>>, Result<Box<Prepared>>),
    Verify(Result<Box<Verified>>),
    Replacement(Box<storage::Replacement>),
    Trashed(Result<PathBuf>),
    Recover(Box<Job>, Result<RecoveryCheck>),
    Cleanup(Box<Job>, Result<()>),
    Metadata(u64, Result<Metadata>),
}

pub(crate) enum Action {
    Lookup(ApprovedQuery),
    Releases(String, u16),
    Local(Slot, PathBuf, PathBuf),
    Vndb(Slot, ImageCandidate, bool, PathBuf),
    Pe(PeSource),
    Icon(PeSource, Stamp, String, u16, u16, PathBuf),
}

pub(crate) enum PeSource {
    Prepared(Box<Job>, PathBuf),
    Installed {
        root: PathBuf,
        origin: RootIdentity,
        entry: PathBuf,
    },
}

impl PeSource {
    pub fn for_task(task: &Task) -> Option<Self> {
        if !task.can_inspect_pe() {
            return None;
        }
        if let Some(existing) = &task.existing {
            return Some(Self::Installed {
                root: existing.root.clone(),
                origin: existing.origin.clone()?,
                entry: existing.entry.clone(),
            });
        }
        Some(Self::Prepared(
            Box::new(task.prepared.clone()?),
            task.entry.clone()?,
        ))
    }

    fn open(&self) -> Result<File> {
        match self {
            Self::Installed {
                root,
                origin,
                entry,
            } => storage::open_installed_entry(root, origin, entry),
            Self::Prepared(job, entry) => storage::open_preview(job, entry),
        }
        .map_err(|_| MetadataError::LocalFileUnavailable.into())
    }

    fn read(
        &self,
        backend: Option<&LocalBackend>,
        kind: ReadKind,
        cache: Option<&Path>,
        expected: Option<Stamp>,
    ) -> Result<(WorkerResponse, Stamp)> {
        let file = self.open()?;
        let stamp = Stamp::of(&file.metadata()?);
        ensure!(
            expected.is_none_or(|expected| stamp == expected),
            MetadataError::LocalFileUnavailable
        );
        let check = file.try_clone()?;
        let response = local_worker::read(backend, file, kind, cache)?;
        ensure!(
            Stamp::of(&check.metadata()?) == stamp,
            MetadataError::LocalFileUnavailable
        );
        Ok((response, stamp))
    }
}

pub(crate) enum Metadata {
    Works(Vec<WorkCandidate>),
    Releases(u16, ReleasePage),
    Artwork(Slot, CachedImage),
    Pe(PeInspection),
}

pub(crate) fn dispatch(
    send: Sender<WorkerEvent>,
    key: String,
    work: Work,
    rar: Option<RarBackend>,
    cancel: Cancellation,
    protected: Vec<PathBuf>,
    move_roots: storage::MoveRoots,
) {
    std::thread::spawn(move || {
        let completion = match work {
            Work::Prepare(job, passwords) => {
                let sender = send.clone();
                let key = key.clone();
                let last = Mutex::new(None);
                let progress = Arc::new(move |progress: Progress| {
                    if let Ok(mut last) = last.lock() {
                        let now = Instant::now();
                        if last.is_none_or(|(phase, sent)| {
                            phase != progress.phase || now - sent >= Duration::from_millis(250)
                        }) {
                            *last = Some((progress.phase, now));
                            let _ = sender.send(WorkerEvent {
                                key: key.clone(),
                                completion: Completion::Progress(progress),
                            });
                        }
                    }
                });
                let mut options = WorkOptions {
                    rar,
                    progress: Some(progress),
                    ..WorkOptions::default()
                };
                let mut attempts = passwords.iter().cloned();
                options.password = attempts.next();
                let result = loop {
                    let result = check_roots(&job, &protected, &cancel).and_then(|()| {
                        if job.plan.mode == storage::ImportMode::Move {
                            storage::prepare_move(&job, &options, &cancel, &protected, &move_roots)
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
                Completion::Prepare(Box::new(job), passwords, result.map(Box::new))
            }
            Work::Verify(job) => {
                let result = check_roots(&job, &protected, &cancel)
                    .and_then(|()| storage::check_job_library(&job, &protected, &cancel))
                    .and_then(|()| {
                        if job.plan.mode == storage::ImportMode::Move {
                            storage::verify_move_for_publish(&job, &cancel, &protected, &move_roots)
                        } else {
                            storage::verify_for_publish(&job, &cancel)
                        }
                    });
                if result
                    .as_ref()
                    .is_err_and(|error| storage::issue(error) == Issue::Conflict)
                {
                    if let Ok(approval) =
                        storage::replacement_candidate(&job, &cancel, &protected, &move_roots)
                    {
                        Completion::Replacement(Box::new(approval))
                    } else {
                        Completion::Verify(result.map(Box::new))
                    }
                } else {
                    Completion::Verify(result.map(Box::new))
                }
            }
            Work::Replace(job, approval) => {
                let result = check_roots(&job, &protected, &cancel)
                    .and_then(|()| storage::check_job_library(&job, &protected, &cancel))
                    .and_then(|()| {
                        storage::verify_replacement(
                            &job,
                            &cancel,
                            &protected,
                            &move_roots,
                            &approval,
                        )
                    });
                Completion::Verify(result.map(Box::new))
            }
            Work::Trash(job) => Completion::Trashed(storage::trash_sources(
                &job,
                &cancel,
                &protected,
                &move_roots,
            )),
            Work::Recover(job) => {
                let checks = check_roots(&job, &protected, &cancel)
                    .and_then(|()| storage::check_job_library(&job, &protected, &cancel));
                let result = match checks {
                    Ok(()) => storage::inspect_recovery(&job, &cancel),
                    Err(error) if storage::issue(&error) == Issue::Conflict => {
                        Ok(RecoveryCheck::Review)
                    }
                    Err(error) => Err(error),
                };
                Completion::Recover(Box::new(job), result)
            }
            Work::Cleanup(job) => {
                let result = storage::cleanup_protected(&job, &protected, &cancel);
                Completion::Cleanup(Box::new(job), result)
            }
        };
        let _ = send.send(WorkerEvent { key, completion });
    });
}

fn check_roots(job: &Job, protected: &[PathBuf], cancel: &Cancellation) -> Result<()> {
    let mut paths = vec![storage::source_scope(&job.plan)?];
    if let (Some(library), Some(destination)) = (&job.plan.library_root, &job.plan.destination) {
        paths.push(library.join(destination));
    }
    storage::check_disjoint(&paths, protected, cancel)
}

pub(crate) fn dispatch_metadata(
    send: Sender<WorkerEvent>,
    key: String,
    token: u64,
    action: Action,
    backend: Option<LocalBackend>,
) {
    std::thread::spawn(move || {
        let result = metadata(action, backend.as_ref());
        let _ = send.send(WorkerEvent {
            key,
            completion: Completion::Metadata(token, result),
        });
    });
}

fn metadata(action: Action, backend: Option<&LocalBackend>) -> Result<Metadata> {
    let client = VndbClient::default();
    Ok(match action {
        Action::Lookup(query) => Metadata::Works(client.lookup(&query)?),
        Action::Releases(work, page) => Metadata::Releases(page, client.releases(&work, page)?),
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
            local_worker::remote(backend, candidate, reveal, &cache)?,
        )?,
        Action::Pe(source) => {
            let (response, stamp) = source.read(backend, ReadKind::Pe, None, None)?;
            match response {
                WorkerResponse::Pe { evidence } => Metadata::Pe(PeInspection { evidence, stamp }),
                WorkerResponse::Error { error } => return Err(error.into()),
                _ => return Err(anyhow!("unexpected local metadata response")),
            }
        }
        Action::Icon(source, stamp, group, language, frame, cache) => image(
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
                    Some(stamp),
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
