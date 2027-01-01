//! Session-side admission. A separate coordinator owns all blocking IPC,
//! process creation and reaping. Only the coordinator publishes events.
mod child;
mod coordinator;
mod wire;

pub(crate) use child::worker;
use crossbeam_channel::{bounded, Receiver, Sender};
use http_download_engine::{Error, Limits, Outcome, Progress, Replay};
use std::{
    fs::File,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};
use wdeck_storage::downloads::Seal;

type Completion = Result<(Outcome, Box<Seal>), Error>;

const ACTIVE: usize = 4;
const MAX_CHECKPOINT: usize = 164_228;
const REPORT_LIMIT: usize = 8;
const START_LIMIT: usize = 16;

pub(crate) struct Job {
    pub file: File,
    pub url: String,
    pub replay: Replay,
    pub direct: bool,
    pub proxy: Option<String>,
    pub no_proxy: String,
    pub max_bytes: u64,
    pub resume: Option<Vec<u8>>,
    pub fallback: Option<Vec<u8>>,
}

pub(crate) enum Event {
    Progress {
        token: u64,
        progress: Progress,
    },
    Checkpoint {
        token: u64,
        sequence: u64,
        bytes: u64,
        data: Vec<u8>,
    },
    Finished {
        token: u64,
        result: Completion,
        lost: bool,
    },
}

struct Commit {
    sequence: u64,
    deadline: Instant,
    accepted: Option<bool>,
}

struct Slot {
    token: u64,
    // Take exactly once. An unacknowledged send may already have issued GET.
    job: Option<Job>,
    cancelled: bool,
    stop_by: Option<Instant>,
    commit: Option<Commit>,
}

#[derive(Default)]
struct Queue {
    slots: Vec<Slot>,
    limits: Limits,
    changed: bool,
    closed: bool,
    running: bool,
}

impl Queue {
    fn find(&mut self, token: u64) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|s| s.token == token)
    }
}

pub(crate) struct Pool {
    queue: Arc<Mutex<Queue>>,
    wake: Sender<()>,
    events: Sender<Event>,
}

impl Pool {
    pub(crate) fn new() -> (Self, Receiver<Event>) {
        let queue = Arc::new(Mutex::new(Queue::default()));
        let (wake, ready) = bounded(1);
        // At admission there are fewer than START_LIMIT events. Each
        // registered job can add one unacknowledged snapshot and a terminal.
        let (events, receiver) = bounded(START_LIMIT + ACTIVE * 2);
        let state = queue.clone();
        let publisher = events.clone();
        let _ = thread::Builder::new()
            .name("download-broker".into())
            .spawn(move || {
                coordinator::run(state, publisher, ready);
            });
        (
            Self {
                queue,
                wake,
                events,
            },
            receiver,
        )
    }

    /// The caller owns globally unique attempt tokens and durable replay
    /// intent. A rejected submission never reaches the child.
    pub(crate) fn start(&self, token: u64, job: Job) -> bool {
        if job.url.len() > 8192
            || job.no_proxy.len() > 32768
            || job.proxy.as_ref().is_some_and(|s| s.len() > 8192)
            || job.resume.is_some() && job.fallback.is_some()
            || job
                .resume
                .as_ref()
                .or(job.fallback.as_ref())
                .is_some_and(|v| v.is_empty() || v.len() > MAX_CHECKPOINT)
        {
            return false;
        }
        let mut queue = self.queue.lock().unwrap();
        if queue.slots.len() >= ACTIVE
            || self.events.len() >= START_LIMIT
            || queue.find(token).is_some()
        {
            return false;
        }
        queue.slots.push(Slot {
            token,
            job: Some(job),
            cancelled: false,
            stop_by: None,
            commit: None,
        });
        if let Err(crossbeam_channel::TrySendError::Disconnected(())) = self.wake.try_send(()) {
            queue.slots.pop();
            return false;
        }
        true
    }

    pub(super) fn idle(&self) -> bool {
        let queue = self.queue.lock().unwrap();
        !queue.running && queue.slots.is_empty()
    }

    pub(crate) fn cancel(&self, token: u64) {
        if let Some(slot) = self.queue.lock().unwrap().find(token) {
            slot.cancelled = true;
            let _ = self.wake.try_send(());
        }
    }

    pub(crate) fn ack(&self, token: u64, sequence: u64, accepted: bool) {
        let mut queue = self.queue.lock().unwrap();
        let Some(commit) = queue.find(token).and_then(|s| s.commit.as_mut()) else {
            return;
        };
        if commit.sequence == sequence && commit.accepted.is_none() {
            commit.accepted = Some(accepted);
            let _ = self.wake.try_send(());
        }
    }

    pub(crate) fn limits(&self, limits: Limits) {
        let maximum = Limits::default();
        if !(1..=maximum.connections).contains(&limits.connections)
            || !(1..=maximum.per_origin).contains(&limits.per_origin)
            || limits.bytes_per_second == Some(0)
        {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        queue.limits = limits;
        queue.changed = true;
        let _ = self.wake.try_send(());
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.queue.lock().unwrap().closed = true;
        let _ = self.wake.try_send(());
    }
}

#[cfg(test)]
mod tests;
