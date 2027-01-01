//! One operation per non-privileged Auth process. No IPC or logging of answers.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread::JoinHandle;
use std::time::Duration;

use zeroize::Zeroizing;

#[cfg(any(test, feature = "native"))]
mod conversation;
#[cfg(feature = "native")]
mod native;
#[cfg(feature = "surface")]
pub mod surface;

pub const AUTH_LIMIT: Duration = Duration::from_secs(180);
pub const OPERATION_LIMIT: Duration = Duration::from_secs(600);
const ANSWER_LIMIT: usize = 1024;
#[cfg(any(test, feature = "native", feature = "surface"))]
const EVENT_CAPACITY: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Operation {
    pub id: [u8; 16],
    pub target: [u8; 32],
}

/// Only a reply from the owner of the operation can establish these states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Unknown,
    Verifying,
    Accepted,
    Complete,
    Denied,
    Cancelled,
    Failed,
    Desktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    Later,
    Busy,
}

/// Reserved for the in-process display/input barrier. There is deliberately
/// no constructor until that integration can establish trusted presentation.
pub struct TrustedDisplay {
    operation: Operation,
    #[cfg(feature = "surface")]
    window: surface::ProtectedWindow,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    generation: u64,
    step: u32,
}

pub enum Event {
    /// The only account, already selected by the agent.
    Selected(u32),
    Choose {
        turn: Turn,
        uids: Vec<u32>,
    },
    Prompt {
        turn: Turn,
        label: String,
        echo_on: bool,
    },
    Notice {
        text: String,
        error: bool,
    },
    /// Erase any pending UI input. Wait for the operation's own receipt.
    Close,
}

/// No Debug, Clone or serialization. The UI must also erase its own buffer.
pub struct Answer(Zeroizing<Vec<u8>>);

impl Answer {
    pub fn new(value: &str) -> Option<Self> {
        if value.len() > ANSWER_LIMIT || value.contains(['\0', '\r', '\n']) {
            return None;
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(value.len() + 1));
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
        Some(Self(bytes))
    }

    pub fn is_empty(&self) -> bool {
        self.0.len() == 1
    }
}

pub enum Input {
    Choose(Turn, usize),
    Answer(Turn, Answer),
}

pub struct Session {
    events: mpsc::Receiver<Event>,
    input: mpsc::SyncSender<Input>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<Status, Unavailable>>>,
}

impl Session {
    pub fn next_event(&self) -> Option<Event> {
        if self.stop.load(Ordering::Acquire) || self.worker.as_ref()?.is_finished() {
            return None;
        }
        self.events.try_recv().ok()
    }

    pub fn submit(&self, input: Input) -> bool {
        !self.stop.load(Ordering::Acquire)
            && self.worker.as_ref().is_some_and(|w| !w.is_finished())
            && self.input.try_send(input).is_ok()
    }

    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Consume the terminal result once. Calling this does not block the UI.
    pub fn try_result(&mut self) -> Option<Result<Status, Unavailable>> {
        if self.worker.as_ref()?.is_finished() {
            self.cancel();
            Some(self.worker.take()?.join().unwrap_or(Ok(Status::Unknown)))
        } else {
            None
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// No system request is made without trusted presentation.
pub fn start(
    operation: Operation,
    display: Option<TrustedDisplay>,
) -> Result<Session, Unavailable> {
    let _display = display
        .filter(|grant| grant.operation == operation)
        .ok_or(Unavailable::Later)?;
    #[cfg(feature = "native")]
    return conversation::spawn(operation, native::Agent::open);
    #[cfg(not(feature = "native"))]
    {
        Err(Unavailable::Later)
    }
}

/// A bounded, read-only call for a background worker. Never resubmits Apply.
pub fn status(operation: Operation) -> Status {
    #[cfg(feature = "native")]
    return native::status(operation);
    #[cfg(not(feature = "native"))]
    {
        let _ = operation;
        Status::Unknown
    }
}
