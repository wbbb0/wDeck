use super::*;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

#[cfg(test)]
mod tests;

static LIVE: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicU64 = AtomicU64::new(1);

pub(super) enum Signal {
    Identities(Vec<u32>),
    Prompt(String, bool),
    Notice(String, bool),
    Closed,
    Receipt(Status),
    Lost,
    Unsupported,
}

pub(super) trait Driver {
    fn next(&mut self) -> Option<Signal>;
    fn choose(&mut self, index: usize) -> bool;
    fn answer(&mut self, value: &Answer) -> bool;
    fn cancel(&mut self) -> Status;
    fn status(&mut self) -> Status;
}

pub(super) fn spawn<D: Driver + 'static>(
    operation: Operation,
    open: fn(Operation) -> Option<D>,
) -> Result<Session, Unavailable> {
    if LIVE.swap(true, Ordering::AcqRel) {
        return Err(Unavailable::Busy);
    }
    struct Lease;
    impl Drop for Lease {
        fn drop(&mut self) {
            LIVE.store(false, Ordering::Release);
        }
    }
    let lease = Lease;
    let (send, events) = mpsc::sync_channel(EVENT_CAPACITY);
    let (input, receive) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let control = Control {
        cancel: stop.clone(),
        events: send,
        input: receive,
        step: Turn {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            step: 0,
        },
        pending: Pending::None,
    };
    let worker = std::thread::Builder::new()
        .name("auth".into())
        .spawn(move || {
            let _lease = lease;
            if control.cancel.load(Ordering::Acquire) {
                return Err(Unavailable::Later);
            }
            let mut driver = open(operation).ok_or(Unavailable::Later)?;
            if control.cancel.load(Ordering::Acquire) {
                return Err(Unavailable::Later);
            }
            control.run(&mut driver, AUTH_LIMIT)
        })
        .map_err(|_| Unavailable::Later)?;
    Ok(Session {
        events,
        input,
        stop,
        worker: Some(worker),
    })
}

#[derive(Clone, Copy)]
enum Pending {
    None,
    Choice(usize),
    Answer,
}

pub(super) struct Control {
    cancel: Arc<AtomicBool>,
    events: mpsc::SyncSender<Event>,
    input: mpsc::Receiver<Input>,
    step: Turn,
    pending: Pending,
}

impl Control {
    fn signal(&mut self, driver: &mut impl Driver, signal: Signal) -> Option<Status> {
        let event = match signal {
            Signal::Identities(uids) => {
                self.step.step += 1;
                self.pending = Pending::None;
                match uids.len() {
                    1 if driver.choose(0) => Event::Selected(uids[0]),
                    2..=16 => {
                        self.pending = Pending::Choice(uids.len());
                        Event::Choose {
                            turn: self.step,
                            uids,
                        }
                    }
                    _ => return Some(driver.cancel()),
                }
            }
            Signal::Prompt(label, echo_on) => {
                self.step.step += 1;
                self.pending = Pending::Answer;
                Event::Prompt {
                    turn: self.step,
                    label,
                    echo_on,
                }
            }
            Signal::Notice(text, error) => Event::Notice { text, error },
            Signal::Closed => {
                self.pending = Pending::None;
                Event::Close
            }
            Signal::Receipt(status) => return Some(status),
            Signal::Lost => return Some(driver.status()),
            Signal::Unsupported => return Some(driver.cancel()),
        };
        self.events.try_send(event).err().map(|_| driver.cancel())
    }

    fn input(&mut self, driver: &mut impl Driver, input: Input) -> bool {
        let sent = match (self.pending, input) {
            (Pending::Choice(count), Input::Choose(turn, index))
                if turn == self.step && index < count =>
            {
                driver.choose(index)
            }
            (Pending::Answer, Input::Answer(turn, answer)) if turn == self.step => {
                driver.answer(&answer)
            }
            _ => return true, // Stale or unrelated input, including queued double clicks.
        };
        self.pending = Pending::None;
        sent
    }

    fn run(mut self, driver: &mut impl Driver, limit: Duration) -> Result<Status, Unavailable> {
        let start = Instant::now();
        loop {
            if self.cancel.load(Ordering::Acquire) || start.elapsed() >= limit {
                return Ok(driver.cancel());
            }
            if let Some(signal) = driver.next() {
                let unsupported = matches!(signal, Signal::Unsupported);
                if let Some(result) = self.signal(driver, signal) {
                    return if unsupported && result == Status::Cancelled {
                        Err(Unavailable::Later)
                    } else {
                        Ok(result)
                    };
                }
                continue;
            }
            match self.input.recv_timeout(Duration::from_millis(20)) {
                Ok(input) => {
                    if self.cancel.load(Ordering::Acquire)
                        || start.elapsed() >= limit
                        || !self.input(driver, input)
                    {
                        return Ok(driver.cancel());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(driver.cancel()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}
