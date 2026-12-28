//! The session owns intent, one blocking thread owns all freezer handles.
//! Each run has one latest value. A full signal queue already guarantees
//! another reconciliation, so even a burst cannot drop a wake-up request.
use super::*;
use std::sync::{
    atomic::{AtomicBool, AtomicU64},
    Arc, Mutex, Weak,
};

#[derive(Default)]
struct Desired {
    revision: AtomicU64,
    recheck: AtomicBool,
}

impl Desired {
    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn take(&self) -> (u64, bool) {
        // Clear before starting any I/O so a concurrent update can rearm it.
        let recheck = self.recheck.swap(false, Ordering::AcqRel);
        (self.revision(), recheck)
    }
}

#[derive(Default)]
pub(super) struct Intent(Arc<Desired>);

impl Intent {
    pub fn revision(&self) -> u64 {
        self.0.revision()
    }
    pub fn wants_pause(&self) -> bool {
        self.revision() % 2 == 1
    }
    pub fn request(&self, pause: bool, worker: &Worker) {
        if pause != self.wants_pause() {
            // The session is the only writer. Even revisions mean running.
            self.0.revision.fetch_add(1, Ordering::Release);
            worker.signal();
        }
    }

    pub fn recheck(&self, worker: &Worker) {
        if self.wants_pause() && !self.0.recheck.swap(true, Ordering::Release) {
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
    intent: Weak<Desired>,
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
    fn priority(&self, now: Instant) -> Option<u8> {
        if self.retiring {
            return self.check.filter(|t| *t <= now).map(|_| 3);
        }
        let Some(intent) = self.intent.upgrade() else {
            return Some(0);
        };
        let revision = intent.revision();
        if revision != self.seen {
            return Some(if revision.is_multiple_of(2) { 0 } else { 2 });
        }
        if revision % 2 == 1 && intent.recheck.load(Ordering::Acquire) {
            return Some(1);
        }
        self.check.filter(|due| *due <= now).map(|_| 3)
    }

    fn confirm_frozen(&mut self, changed: bool, recheck: bool) -> bool {
        if changed && !self.freezer.pending() {
            self.freezer.freeze()
        } else if recheck {
            self.freezer.verify_frozen()
        } else {
            self.freezer.frozen()
        }
    }

    fn apply(&mut self, revision: u64, recheck: bool) -> Option<Reply> {
        let changed = self.seen != revision;
        self.seen = revision;
        let wants_pause = revision % 2 == 1;
        let state = if wants_pause && self.confirm_frozen(changed, recheck) {
            Actual::Paused
        } else if !self.freezer.pending() || !wants_pause && self.freezer.thaw() {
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
            let Some((revision, recheck)) = leases[index].intent.upgrade().map(|i| i.take()) else {
                if leases[index].freezer.thaw() {
                    leases.swap_remove(index);
                } else {
                    leases[index].retiring = true;
                    leases[index].check = Some(Instant::now() + Duration::from_millis(500));
                }
                continue;
            };
            if let Some(reply) = leases[index].apply(revision, recheck) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_updates_coalesce_and_rearm_during_a_check() {
        let (tx, signals) = bounded(1);
        let worker = Worker {
            tx,
            pending: Pending::default(),
            events: crossbeam_channel::never(),
        };
        let intent = Intent::default();
        intent.recheck(&worker);
        assert!(signals.is_empty());
        assert_eq!(intent.0.take(), (0, false));
        intent.request(true, &worker);
        assert_eq!(signals.try_recv(), Ok(()));
        intent.recheck(&worker);
        assert_eq!(signals.try_recv(), Ok(()));
        for _ in 0..10 {
            intent.recheck(&worker);
        }
        assert!(signals.is_empty());
        assert_eq!(intent.0.take(), (1, true));

        // Another update arrives while the worker is checking the first.
        intent.recheck(&worker);
        assert_eq!(signals.try_recv(), Ok(()));
        assert_eq!(intent.0.take(), (1, true));
        assert_eq!(intent.0.take(), (1, false));

        intent.recheck(&worker);
        intent.request(false, &worker);
        assert_eq!(signals.try_recv(), Ok(()));
        assert_eq!(intent.0.take(), (2, true));
        assert_eq!(intent.0.take(), (2, false));
    }
}
