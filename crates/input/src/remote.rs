//! The controller owns the foreground lease. A connection receives only the
//! ability to submit ordered actions for an already published input epoch.
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Instant,
};

pub const MAX_TEXT_BYTES: usize = 8192;
pub const MAX_MOVE: i16 = 4096;
pub const MAX_SCROLL: i16 = 32;
pub const MAX_GROUPS: usize = 8;
pub const MAX_QUEUE: usize = 128;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    External,
    Internal { editor: u64 },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub generation: u64,
    pub window: u32,
    pub host: Host,
    pub pointer: bool,
    pub text: bool,
}

pub enum Action {
    Move(i16, i16),
    Scroll(i16, i16),
    Button(Button, bool),
    Click(Button),
    Text(String),
}

impl Action {
    fn valid(&self) -> bool {
        (match self {
            Self::Text(text) => {
                !text.is_empty()
                    && text.len() <= MAX_TEXT_BYTES
                    && !text
                        .chars()
                        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            }
            Self::Move(x, y) => *x != 0 || *y != 0,
            Self::Scroll(x, y) => *x != 0 || *y != 0,
            _ => true,
        }) && match self {
            Self::Move(x, y) => {
                x.unsigned_abs() <= MAX_MOVE as u16 && y.unsigned_abs() <= MAX_MOVE as u16
            }
            Self::Scroll(x, y) => {
                x.unsigned_abs() <= MAX_SCROLL as u16 && y.unsigned_abs() <= MAX_SCROLL as u16
            }
            _ => true,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reason {
    Ready,
    #[default]
    Disabled,
    Unavailable,
    Local,
    Untrusted,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub epoch: u64,
    pub reason: Reason,
    pub remaining_ms: u32,
    pub text: bool,
    pub pointer: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    Rejected,
    Partial,
    Unknown,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Config {
    enabled: bool,
    connection: u64,
    target: Option<Target>,
}
struct Shared {
    #[cfg(target_os = "linux")]
    wake: Arc<crate::wake::Wake>,
    enabled: AtomicBool,
    revision: AtomicU64,
    state: Mutex<State>,
}
impl Shared {
    fn notify(&self) {
        #[cfg(target_os = "linux")]
        self.wake.notify();
    }
    fn revoke(&self, state: &mut State) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        state.status = Status {
            reason: if state.config.enabled {
                Reason::Unavailable
            } else {
                Reason::Disabled
            },
            ..Status::default()
        };
        state.deadline = None;
        state.text_pending = false;
        for item in state.queue.drain(..) {
            let _ = item.reply.send(Outcome::Rejected);
        }
        self.notify();
    }
}
#[derive(Default)]
struct State {
    config: Config,
    binding: u64,
    status: Status,
    deadline: Option<Instant>,
    last: u64,
    text_pending: bool,
    queue: VecDeque<Item>,
}
impl State {
    fn status(&self) -> Status {
        let remaining_ms = self.deadline.map_or(0, |t| {
            t.saturating_duration_since(Instant::now())
                .as_nanos()
                .div_ceil(1_000_000) as u32
        });
        Status {
            remaining_ms,
            ..self.status
        }
    }
}
struct Item {
    epoch: u64,
    action: Action,
    queued: Instant,
    reply: mpsc::Sender<Outcome>,
}
#[derive(Clone)]
pub struct Control(Arc<Shared>);
impl Control {
    pub(crate) fn new(#[cfg(target_os = "linux")] wake: Arc<crate::wake::Wake>) -> Self {
        Self(Arc::new(Shared {
            #[cfg(target_os = "linux")]
            wake,
            enabled: AtomicBool::new(false),
            revision: AtomicU64::new(1),
            state: Mutex::default(),
        }))
    }

    pub fn configure(&self, enabled: bool, connection: u64, target: Option<Target>) {
        let config = if enabled {
            Config {
                enabled,
                connection,
                target,
            }
        } else {
            Config::default()
        };
        let mut s = self.0.state.lock().unwrap();
        if config == s.config {
            return;
        }
        if s.config.connection != config.connection || s.config.enabled != enabled {
            s.binding = s.binding.wrapping_add(1);
            s.last = 0;
        }
        s.config = config;
        self.0.enabled.store(enabled, Ordering::Release);
        self.0.revoke(&mut s);
    }
    pub fn status(&self) -> Status {
        self.0.state.lock().unwrap().status()
    }
    pub fn sender(&self, connection: u64) -> Sender {
        let s = self.0.state.lock().unwrap();
        Sender {
            shared: self.0.clone(),
            connection,
            binding: s.binding,
        }
    }
}
#[derive(Clone)]
pub struct Sender {
    shared: Arc<Shared>,
    connection: u64,
    binding: u64,
}
impl Sender {
    fn current(&self, s: &State) -> bool {
        self.connection != 0
            && self.connection == s.config.connection
            && self.binding == s.binding
            && s.config.enabled
    }
    pub fn status(&self) -> Status {
        let s = self.shared.state.lock().unwrap();
        if self.current(&s) {
            s.status()
        } else {
            Status::default()
        }
    }
    pub fn cancel(&self) {
        let mut s = self.shared.state.lock().unwrap();
        if self.current(&s) {
            self.shared.revoke(&mut s);
        }
    }
    pub fn submit(
        &self,
        epoch: u64,
        sequence: u64,
        action: Action,
    ) -> Result<mpsc::Receiver<Outcome>, Outcome> {
        if !action.valid() {
            return Err(Outcome::Rejected);
        }
        let mut s = self.shared.state.lock().unwrap();
        if !self.current(&s) || epoch == 0 || epoch != s.status.epoch || sequence <= s.last {
            return Err(Outcome::Rejected);
        }
        s.last = sequence;
        let text = matches!(action, Action::Text(_));
        if (text && (!s.status.text || s.text_pending)) || (!text && !s.status.pointer) {
            return Err(Outcome::Rejected);
        }
        if s.queue.len() >= MAX_QUEUE {
            self.shared.revoke(&mut s);
            return Err(Outcome::Rejected);
        }
        let (reply, rx) = mpsc::channel();
        s.text_pending |= text;
        s.queue.push_back(Item {
            epoch,
            action,
            queued: Instant::now(),
            reply,
        });
        drop(s);
        self.shared.notify();
        Ok(rx)
    }
}
