use crate::{
    budget::Ticket,
    checkpoint::Prefix,
    transfer::{self, Job, Mode, Reply},
    Cancellation, Checkpoint, Error, Outcome, Progress, Replay, Request,
};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::File,
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt},
    },
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use url::Url;

pub(super) struct Stop<'a> {
    cancel: &'a Cancellation,
    abort: Cancellation,
}

impl Stop<'_> {
    pub fn check(&self) -> Result<(), Error> {
        if self.cancel.is_cancelled() || self.abort.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// A callback panic also revokes outstanding work before scope joins.
struct Abort<'a>(&'a Cancellation);
impl Drop for Abort<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.cancel();
        }
    }
}

struct State {
    checkpoint: Option<Checkpoint>,
    progress: Progress,
}

pub(super) struct Shared<'a> {
    pub file: &'a File,
    pub request: &'a Request,
    pub stop: Stop<'a>,
    state: Mutex<State>,
}

impl Shared<'_> {
    pub fn metadata(&self, total: Option<u64>, filename: Option<String>) {
        let mut state = self.state.lock().unwrap();
        state.progress.total = total;
        if state.progress.filename.is_none() {
            state.progress.filename = filename;
        }
    }

    pub fn update(&self, index: usize, bytes: u64, hash: &Sha256) {
        let mut state = self.state.lock().unwrap();
        if let Some(cp) = &mut state.checkpoint {
            let prefix = &mut cp.prefixes[index];
            let delta = bytes - prefix.bytes;
            *prefix = Prefix {
                bytes,
                digest: hash.clone().finalize().into(),
            };
            state.progress.bytes += delta;
        } else {
            state.progress.bytes = bytes;
        }
    }
}

fn priority(error: Error) -> u8 {
    match error {
        Error::Io(_) | Error::CheckpointRejected => 3,
        Error::Cancelled => 0,
        Error::RangeIgnored => 1,
        _ => 2,
    }
}

struct Driver<'a> {
    ticket: Ticket,
    progress: &'a mut dyn FnMut(Progress),
    commit: &'a mut dyn FnMut(&Checkpoint) -> bool,
    last_report: Option<(Instant, Progress)>,
    last_flush: Instant,
    saved: u64,
}

impl Driver<'_> {
    fn report(&mut self, shared: &Shared<'_>, terminal: bool) {
        if !terminal
            && self
                .last_report
                .as_ref()
                .is_some_and(|(t, _)| t.elapsed() < Duration::from_millis(250))
        {
            return;
        }
        let progress = shared.state.lock().unwrap().progress.clone();
        if self
            .last_report
            .as_ref()
            .is_none_or(|(_, p)| *p != progress)
        {
            self.last_report = Some((Instant::now(), progress.clone()));
            (self.progress)(progress);
        }
    }

    fn flush(&mut self, shared: &Shared<'_>, terminal: bool) -> Result<(), Error> {
        let snapshot = {
            let mut state = shared.state.lock().unwrap();
            let bytes = state.progress.bytes;
            if !terminal
                && (bytes == self.saved || self.last_flush.elapsed() < Duration::from_secs(2))
            {
                return Ok(());
            }
            let Some(cp) = &mut state.checkpoint else {
                drop(state);
                if terminal {
                    shared.file.sync_data()?;
                }
                return Ok(());
            };
            // Snapshot only prefixes whose positional writes have returned.
            // Other writers may advance while sync and persistence run.
            cp.sequence = cp
                .sequence
                .checked_add(1)
                .filter(|v| *v < u64::MAX)
                .ok_or(Error::InvalidCheckpoint)?;
            cp.clone()
        };
        shared.file.sync_data()?;
        if !(self.commit)(&snapshot) {
            return Err(Error::CheckpointRejected);
        }
        self.saved = snapshot.bytes();
        self.last_flush = Instant::now();
        Ok(())
    }

    fn run(&mut self, shared: &Shared<'_>, mut pending: VecDeque<Job>) -> Result<Reply, Error> {
        thread::scope(|scope| {
            let mut active: Vec<thread::ScopedJoinHandle<'_, Result<(Job, Reply), Error>>> =
                Vec::new();
            let mut reply = Reply::Done;
            let _abort = Abort(&shared.stop.abort);
            let mut run = || -> Result<(), Error> {
                while !active.is_empty() || !pending.is_empty() {
                    shared.stop.check()?;
                    while let Some(i) = active.iter().position(|h| h.is_finished()) {
                        let (mut job, result) =
                            active.swap_remove(i).join().map_err(|_| Error::Network)??;
                        match result {
                            Reply::Redirect(url) => {
                                job.url = Arc::new(url);
                                job.hops += 1;
                                pending.push_front(job);
                            }
                            other => reply = other,
                        }
                    }
                    while active.len() < shared.request.workers && !pending.is_empty() {
                        shared.stop.check()?;
                        let Some(slot) = self.ticket.acquire(pending[0].origin())? else {
                            break;
                        };
                        let concurrent = slot.concurrent;
                        let job = pending.pop_front().unwrap();
                        active.push(
                            thread::Builder::new()
                                .name("http-range".into())
                                .spawn_scoped(scope, move || {
                                    let _slot = slot;
                                    let result = transfer::perform(shared, &job);
                                    if result.is_err() {
                                        shared.stop.abort.cancel();
                                    }
                                    result.map(|res| (job, res))
                                })?,
                        );
                        let mut state = shared.state.lock().unwrap();
                        state.progress.workers = state.progress.workers.max(concurrent);
                    }
                    if !active.is_empty() || !pending.is_empty() {
                        self.report(shared, false);
                        self.flush(shared, false)?;
                        if (pending.is_empty() || active.len() == shared.request.workers)
                            && !active.iter().any(|h| h.is_finished())
                        {
                            crate::budget::wait();
                        }
                    }
                }
                Ok(())
            };
            let mut result = run();
            if result.is_err() {
                shared.stop.abort.cancel();
            }
            // A sibling may observe cancellation before the failing worker
            // returns. Never lose the cause or downgrade it to a reset offer.
            for handle in active {
                let error = handle.join().unwrap_or(Err(Error::Network)).err();
                if let Some(err) = error {
                    result = match result {
                        Err(old) if priority(old) >= priority(err) => Err(old),
                        _ => Err(err),
                    };
                }
            }
            result.map(|_| reply)
        })
    }

    fn pieces(
        &mut self,
        shared: &Shared<'_>,
        source: &Arc<Url>,
        cp: Checkpoint,
        work: Vec<(usize, Sha256)>,
    ) -> Result<(), Error> {
        let mut pending = VecDeque::new();
        let tag: Arc<str> = Arc::from(cp.tag.as_str());
        let mut ranges = cp.ranges().enumerate();
        for (i, hash) in work {
            let (_, (range, prefix)) = ranges.find(|(index, _)| *index == i).unwrap();
            pending.push_back(Job::new(
                source,
                Mode::Piece {
                    index: i,
                    first: range.start + prefix,
                    end: range.end,
                    prefix,
                    total: cp.total(),
                    tag: tag.clone(),
                    resource: cp.resource,
                    hash,
                },
            ));
        }
        drop(ranges);
        self.saved = cp.bytes();
        let total = cp.total();
        {
            let mut state = shared.state.lock().unwrap();
            state.progress.total = Some(total);
            state.progress.bytes = self.saved;
            state.progress.resumable = true;
            state.checkpoint = Some(cp);
        }
        self.run(shared, pending)?;
        if shared.state.lock().unwrap().progress.bytes != total {
            return Err(Error::Protocol);
        }
        Ok(())
    }

    fn execute(
        &mut self,
        shared: &Shared<'_>,
        source: &Arc<Url>,
        resume: Option<&Checkpoint>,
    ) -> Result<(), Error> {
        if let Some(cp) = resume {
            let work = cp.verify(shared.file, source, shared.stop.cancel)?;
            return self.pieces(shared, source, cp.clone(), work);
        }
        let mode = if shared.request.replay == Replay::Allowed && !shared.request.single_stream {
            Mode::Probe
        } else {
            Mode::Whole(shared.request.expected.clone())
        };
        let mut job = Job::new(source, mode);
        loop {
            match self.run(shared, [job].into())? {
                Reply::Done => return Ok(()),
                Reply::Split {
                    resource,
                    tag,
                    total,
                } => {
                    let cp = Checkpoint::new(source, &resource, tag, total);
                    let work = (0..cp.prefixes.len()).map(|i| (i, Sha256::new())).collect();
                    return self.pieces(shared, source, cp, work);
                }
                Reply::Full(expected) => {
                    job = Job::new(source, Mode::Whole(Some(expected)));
                }
                Reply::Redirect(_) => unreachable!(),
            }
        }
    }
}

/// Blocking operation. Run on a caller-owned background thread. The caller
/// must retain exclusive control of this file through return. A checkpoint
/// callback must return true only after durably accepting the new sequence.
/// All workers have stopped when this returns, including on cancellation.
pub fn download(
    request: &Request,
    file: &File,
    resume: Option<&Checkpoint>,
    cancel: &Cancellation,
    mut progress: impl FnMut(Progress),
    mut commit: impl FnMut(&Checkpoint) -> bool,
) -> Result<Outcome, Error> {
    let source = Arc::new(request.validate()?);
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if resume.is_some() && (request.replay != Replay::Allowed || request.single_stream) {
        return Err(Error::InvalidRequest);
    }
    if resume.is_some_and(|cp| cp.total() > request.max_bytes) {
        return Err(Error::Limit);
    }
    let meta = file.metadata()?;
    let ticket = Ticket::register((meta.dev(), meta.ino()))?;
    // SAFETY: F_GETFL takes no extra argument. File keeps the descriptor live.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if !meta.is_file()
        || flags < 0
        || flags & libc::O_APPEND != 0
        || flags & libc::O_ACCMODE != libc::O_RDWR
        || file.metadata()?.len() > resume.map_or(0, Checkpoint::total)
    {
        return Err(Error::InvalidTarget);
    }
    let shared = Shared {
        file,
        request,
        stop: Stop {
            cancel,
            abort: Cancellation::default(),
        },
        state: Mutex::new(State {
            checkpoint: None,
            progress: Progress {
                bytes: 0,
                total: None,
                workers: 0,
                resumable: false,
                filename: None,
            },
        }),
    };
    let mut driver = Driver {
        ticket,
        progress: &mut progress,
        commit: &mut commit,
        last_report: None,
        last_flush: Instant::now(),
        saved: 0,
    };
    let result = driver.execute(&shared, &source, resume);
    if !matches!(result, Err(Error::CheckpointRejected | Error::Io(_))) {
        driver.flush(&shared, true)?;
    }
    driver.report(&shared, true);
    result?;
    shared.stop.check()?;
    let p = shared.state.into_inner().unwrap().progress;
    if file.metadata()?.len() != p.bytes {
        return Err(Error::InvalidTarget);
    }
    if request.direct_file {
        // Inspect the assembled prefix once, including decoded and resumed files.
        // An expired link can return a login page labelled as a binary download.
        let mut buf = [0u8; 1024];
        let prefix = &mut buf[..p.bytes.min(1024) as usize];
        file.read_exact_at(prefix, 0)?;
        let mut prefix = prefix
            .strip_prefix(b"\xEF\xBB\xBF")
            .unwrap_or(prefix)
            .trim_ascii_start();
        // Skip common markup preambles without scanning past the prefix.
        loop {
            let end: &[u8] = if prefix.starts_with(b"<!--") {
                b"-->"
            } else if prefix.starts_with(b"<?xml") {
                b"?>"
            } else {
                break;
            };
            let Some(at) = prefix.windows(end.len()).position(|w| w == end) else {
                break;
            };
            prefix = prefix[at + end.len()..].trim_ascii_start();
        }
        if [
            "<!doctype html",
            "<html",
            "<head",
            "<body",
            "<form",
            "<title",
            "<script",
        ]
        .iter()
        .any(|tag| {
            prefix
                .get(..tag.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(tag.as_bytes()))
                && prefix
                    .get(tag.len())
                    .is_none_or(|b| *b == b'>' || b.is_ascii_whitespace())
        }) {
            return Err(Error::Protocol);
        }
    }
    Ok(Outcome {
        bytes: p.bytes,
        workers: p.workers,
        filename: p.filename,
    })
}
