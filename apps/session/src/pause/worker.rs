//! The session owns intent, one blocking thread owns all freezer handles.
//! Each run has one latest value. A full signal queue already guarantees
//! another reconciliation, so even a burst cannot drop a wake-up request.
use super::*;
use std::sync::{atomic::AtomicU64, Arc, Mutex, Weak};

#[derive(Default)]
pub(super) struct Intent(Arc<AtomicU64>);

impl Intent {
    pub fn revision(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
    pub fn wants_pause(&self) -> bool {
        self.revision() % 2 == 1
    }
    pub fn request(&self, pause: bool, worker: &Worker) {
        if pause != self.wants_pause() {
            // The session is the only writer. Even revisions mean running.
            self.0.fetch_add(1, Ordering::Release);
            worker.signal();
        }
    }
}

pub(crate) struct Reply {
    pub run: Uuid,
    pub revision: u64,
    pub(super) state: Actual,
}
struct Lease {
    run: Uuid,
    intent: Weak<AtomicU64>,
    freezer: Box<GameFreezer>,
    seen: u64,
    check: Option<Instant>,
    retiring: bool,
    last: Actual,
}

// Registration transfers the only guard for a launch. Coalesce wakeups,
// never guards. Pending leases are bounded by the number of live runs.
type Pending = Arc<Mutex<Vec<Lease>>>;

pub(super) struct Worker {
    tx: Sender<()>,
    pending: Pending,
    pub events: Receiver<Reply>,
}

impl Worker {
    pub fn new() -> Self {
        let (tx, rx) = bounded(1);
        let pending = Pending::default();
        let inbox = pending.clone();
        let (events, replies) = bounded(32);
        thread::spawn(move || serve(rx, events, inbox));
        Self {
            tx,
            pending,
            events: replies,
        }
    }
    pub fn register(&self, run: Uuid, freezer: Box<GameFreezer>, intent: &Intent) -> bool {
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|lease| lease.intent.strong_count() != 0);
        pending.push(Lease {
            run,
            intent: Arc::downgrade(&intent.0),
            freezer,
            seen: 0,
            check: None,
            retiring: false,
            last: Actual::Running,
        });
        drop(pending);
        !matches!(
            self.tx.try_send(()),
            Err(crossbeam_channel::TrySendError::Disconnected(_))
        )
    }
    pub fn signal(&self) {
        let _ = self.tx.try_send(());
    }
}

impl Lease {
    fn revision(&self) -> Option<u64> {
        self.intent.upgrade().map(|i| i.load(Ordering::Acquire))
    }
    fn priority(&self, now: Instant) -> Option<u8> {
        if self.retiring {
            return self.check.filter(|t| *t <= now).map(|_| 2);
        }
        let Some(revision) = self.revision() else {
            return Some(0);
        };
        if revision != self.seen {
            return Some(if revision.is_multiple_of(2) { 0 } else { 1 });
        }
        self.check.filter(|due| *due <= now).map(|_| 2)
    }
    fn apply(&mut self, revision: u64) -> Option<Reply> {
        let changed = self.seen != revision;
        self.seen = revision;
        let state = if revision % 2 == 1 && changed && self.freezer.freeze() {
            Actual::Paused
        } else if !changed && revision % 2 == 1 && self.freezer.frozen() {
            self.check = Some(Instant::now() + Duration::from_secs(2));
            return None;
        } else if !self.freezer.pending() || revision.is_multiple_of(2) && self.freezer.thaw() {
            Actual::Running
        } else {
            Actual::Recovering
        };
        self.check = match state {
            Actual::Running => None,
            Actual::Paused => Some(Instant::now() + Duration::from_secs(2)),
            Actual::Recovering => Some(Instant::now() + Duration::from_millis(500)),
        };
        let previous = std::mem::replace(&mut self.last, state);
        (changed || previous != state).then_some(Reply {
            run: self.run,
            revision,
            state,
        })
    }
}

fn serve(rx: Receiver<()>, events: Sender<Reply>, pending: Pending) {
    let mut leases = Vec::<Lease>::new();
    loop {
        let now = Instant::now();
        // Re-select after every operation, prioritising releases over new
        // freezes. A group with no outstanding lease costs no periodic I/O.
        if let Some(index) = leases
            .iter()
            .enumerate()
            .filter_map(|(i, l)| Some((i, l.priority(now)?)))
            .min_by_key(|(_, priority)| *priority)
            .map(|(i, _)| i)
        {
            let Some(rev) = leases[index].revision() else {
                if leases[index].freezer.thaw() {
                    leases.swap_remove(index);
                } else {
                    leases[index].retiring = true;
                    leases[index].check = Some(Instant::now() + Duration::from_millis(500));
                }
                continue;
            };
            if let Some(reply) = leases[index].apply(rev) {
                if events.send(reply).is_err() {
                    break;
                }
            }
            continue;
        }
        let command = match leases.iter().filter_map(|l| l.check).min() {
            Some(deadline) => match rx.recv_deadline(deadline) {
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                result => result.ok(),
            },
            None => rx.recv().ok(),
        };
        match command {
            Some(()) => leases.append(&mut pending.lock().unwrap()),
            None => break,
        }
    }
}
