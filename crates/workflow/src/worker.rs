use crate::local_worker::{self, LocalBackend, ReadKind};
use crate::model::Slot;
use anyhow::{anyhow, Result};
use crossbeam_channel::Sender;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wdeck_metadata::{
    ApprovedQuery, CachedImage, ImageCandidate, PeEvidence, ReleasePage, VndbClient, WorkCandidate,
    WorkerResponse,
};
use wdeck_storage::{
    self as storage, Cancellation, Issue, Job, Prepared, Progress, RarBackend, RecoveryCheck,
    SessionPassword, Verified, WorkOptions,
};

pub struct WorkerEvent {
    pub(crate) key: String,
    pub(crate) completion: Completion,
}

pub(crate) enum Work {
    Prepare(Job, Vec<Arc<SessionPassword>>),
    Verify(Job),
    Recover(Job),
    Cleanup(Job),
}

pub(crate) enum Completion {
    Progress(Progress),
    Prepare(Job, Result<Prepared>),
    Verify(Result<Verified>),
    Recover(Job, Result<RecoveryCheck>),
    Cleanup(Job, Result<()>),
    Metadata(u64, Result<Metadata>),
}

pub(crate) enum Action {
    Lookup(ApprovedQuery),
    Releases(String, u16),
    Local(Slot, PathBuf, PathBuf),
    Vndb(Slot, ImageCandidate, bool, PathBuf),
    Pe(Job, PathBuf),
    Icon(Job, PathBuf, String, u16, u16, PathBuf),
}

pub(crate) enum Metadata {
    Works(Vec<WorkCandidate>),
    Releases(u16, ReleasePage),
    Artwork(Slot, CachedImage),
    Pe(PeEvidence),
}

pub(crate) fn dispatch(
    send: Sender<WorkerEvent>,
    key: String,
    work: Work,
    rar: Option<RarBackend>,
    cancel: Cancellation,
    protected: Vec<PathBuf>,
) {
    std::thread::spawn(move || {
        let completion = match work {
            Work::Prepare(job, passwords) => {
                let sender = send.clone();
                let key = key.clone();
                let last = Mutex::new(Instant::now() - Duration::from_millis(250));
                let progress = Arc::new(move |progress| {
                    if let Ok(mut last) = last.lock() {
                        if last.elapsed() >= Duration::from_millis(250) {
                            *last = Instant::now();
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
                let mut attempts = passwords.into_iter();
                options.password = attempts.next();
                let result = loop {
                    let result = check_roots(&job, &protected, &cancel)
                        .and_then(|()| storage::prepare(&job, &options, &cancel));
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
                Completion::Prepare(job, result)
            }
            Work::Verify(job) => {
                let result = check_roots(&job, &protected, &cancel)
                    .and_then(|()| storage::verify_for_publish(&job, &cancel));
                Completion::Verify(result)
            }
            Work::Recover(job) => {
                let result = storage::inspect_recovery(&job, &cancel);
                Completion::Recover(job, result)
            }
            Work::Cleanup(job) => {
                let result = storage::cleanup(&job);
                Completion::Cleanup(job, result)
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
        Action::Pe(job, entry) => {
            match local_worker::read(
                backend,
                storage::open_preview(&job, &entry)?,
                ReadKind::Pe,
                None,
            )? {
                WorkerResponse::Pe { evidence } => Metadata::Pe(evidence),
                WorkerResponse::Error { error } => return Err(error.into()),
                _ => return Err(anyhow!("unexpected local metadata response")),
            }
        }
        Action::Icon(job, entry, group, language, frame, cache) => image(
            Slot::Icon,
            local_worker::read(
                backend,
                storage::open_preview(&job, &entry)?,
                ReadKind::Icon {
                    group,
                    language,
                    frame,
                },
                Some(&cache),
            )?,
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
