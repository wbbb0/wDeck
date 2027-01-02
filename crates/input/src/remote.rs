//! The controller owns the foreground lease. A connection receives only the
//! ability to submit ordered actions for an already published input epoch.
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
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
    fn merge(&mut self, next: &Self) -> bool {
        let (x, y, a, b, max) = match (self, next) {
            (Self::Move(x, y), Self::Move(a, b)) => (x, y, *a, *b, MAX_MOVE),
            (Self::Scroll(x, y), Self::Scroll(a, b))
                if (*x == 0 && *a == 0) || (*y == 0 && *b == 0) =>
            {
                (x, y, *a, *b, MAX_SCROLL)
            }
            _ => return false,
        };
        if x.signum() * a.signum() < 0
            || y.signum() * b.signum() < 0
            || (*x + a).abs() > max
            || (*y + b).abs() > max
        {
            return false;
        }
        *x += a;
        *y += b;
        true
    }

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
    held: AtomicBool,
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
        state.end_insertion();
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
    editor: Option<Insertion>,
    blocked_editor: Option<u64>,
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
    sequence: u64,
    action: Action,
    queued: Instant,
    symbols: u128,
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
            held: AtomicBool::new(true),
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
        if config.target.map(|t| (t.generation, t.host))
            != s.config.target.map(|t| (t.generation, t.host))
        {
            s.blocked_editor = None;
        }
        s.config = config;
        if !enabled {
            self.0.held.store(true, Ordering::Release);
        }
        self.0.enabled.store(enabled, Ordering::Release);
        self.0.revoke(&mut s);
    }
    pub fn local_held(&self) -> bool {
        !self.enabled() || self.0.held.load(Ordering::Acquire)
    }
    pub(crate) fn set_held(&self, held: bool) {
        self.0.held.store(held, Ordering::Release);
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
        // The producer scans the entire string before it takes the seat lock.
        // The input thread maps only distinct printable ASCII symbols, once.
        let symbols = match &action {
            Action::Text(text) => text
                .bytes()
                .try_fold(0u128, |bits, b| {
                    (32..=126).contains(&b).then(|| bits | (1u128 << b))
                })
                .unwrap_or(0),
            _ => 0,
        };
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
        if matches!(action, Action::Click(_) | Action::Button(_, true)) {
            if let Some(Target {
                host: Host::Internal { editor },
                ..
            }) = s.config.target
            {
                s.blocked_editor = Some(editor);
                s.status.text = false;
            }
        }
        s.queue.push_back(Item {
            sequence,
            epoch,
            action,
            queued: Instant::now(),
            symbols,
            reply,
        });
        drop(s);
        self.shared.notify();
        Ok(rx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditorOffer {
    pub epoch: u64,
    pub sequence: u64,
    pub generation: u64,
    pub editor: u64,
}
struct Insertion {
    offer: EditorOffer,
    announced: bool,
    text: Option<String>,
    until: Instant,
    reply: mpsc::Sender<Outcome>,
}
impl State {
    fn end_insertion(&mut self) {
        if let Some(p) = self.editor.take() {
            let _ = p.reply.send(if p.text.is_some() {
                Outcome::Rejected
            } else {
                Outcome::Unknown
            });
            self.text_pending = false;
        }
    }
}
impl Control {
    pub fn take_editor_offer(&self) -> Option<EditorOffer> {
        let mut s = self.0.state.lock().unwrap();
        let p = s.editor.as_mut()?;
        if p.until <= Instant::now() || std::mem::replace(&mut p.announced, true) {
            return None;
        }
        Some(p.offer)
    }
    pub fn editor_text(&self, offer: EditorOffer) -> Option<String> {
        let mut s = self.0.state.lock().unwrap();
        let p = s.editor.as_mut()?;
        if p.offer != offer || !p.announced || p.until <= Instant::now() {
            return None;
        }
        p.text.take()
    }
    pub fn finish_editor(&self, offer: EditorOffer, outcome: Outcome) {
        let mut s = self.0.state.lock().unwrap();
        if let Some(p) = s.editor.take_if(|p| p.offer == offer) {
            let result = if p.text.is_some() {
                Outcome::Rejected
            } else if p.until <= Instant::now() {
                Outcome::Unknown
            } else {
                outcome
            };
            s.text_pending = false;
            let _ = p.reply.send(result);
            self.0.notify();
        }
    }
    pub(crate) fn enabled(&self) -> bool {
        self.0.enabled.load(Ordering::Acquire)
    }
    pub(crate) fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Acquire)
    }
    pub(crate) fn cancel_epoch(&self, epoch: u64) {
        let mut s = self.0.state.lock().unwrap();
        if epoch != 0 && s.status.epoch == epoch {
            self.0.revoke(&mut s);
        }
    }
    pub(crate) fn publish(
        &self,
        reason: Reason,
        deadline: Option<Instant>,
        generation: u64,
        window: Option<u32>,
    ) -> (u64, Option<Target>) {
        let mut s = self.0.state.lock().unwrap();
        let target = s.config.target.filter(|t| {
            s.config.enabled
                && s.config.connection != 0
                && t.generation == generation
                && window == Some(t.window)
                && t.window > 1
        });
        let reason = if !s.config.enabled {
            Reason::Disabled
        } else if reason == Reason::Ready && target.is_none() {
            Reason::Unavailable
        } else {
            reason
        };
        if reason != Reason::Ready {
            if s.status.epoch != 0 {
                self.0.revoke(&mut s);
            }
            s.status = Status {
                reason,
                ..Default::default()
            };
            s.deadline = deadline;
            return (0, None);
        }
        let target = target.unwrap();
        let epoch = self.revision();
        let text = target.text
            && match target.host {
                Host::Internal { editor } => editor != 0 && s.blocked_editor != Some(editor),
                Host::External => true,
            };
        s.deadline = None;
        s.status = Status {
            epoch,
            reason,
            text,
            pointer: target.pointer,
            remaining_ms: 0,
        };
        (epoch, Some(target))
    }
    pub(crate) fn take(&self, epoch: u64, now: Instant) -> (Option<Work>, Option<Instant>) {
        let mut s = self.0.state.lock().unwrap();
        if epoch == 0 || s.status.epoch != epoch {
            return (None, None);
        }
        if let Some(e) = s.editor.as_ref() {
            if e.until > now {
                return (None, Some(e.until));
            }
            s.end_insertion();
        }
        let Some(mut item) = s.queue.pop_front() else {
            return (None, None);
        };
        if item.epoch != epoch
            || now.saturating_duration_since(item.queued) > Duration::from_millis(750)
        {
            let _ = item.reply.send(Outcome::Rejected);
            self.0.revoke(&mut s);
            return (None, Some(now));
        }
        let mut joined = Vec::new();
        while joined.len() + 1 < MAX_GROUPS
            && s.queue
                .front()
                .is_some_and(|next| item.action.merge(&next.action))
        {
            joined.push(s.queue.pop_front().unwrap().reply);
        }
        (
            Some(Work {
                item,
                joined,
                sent: 0,
                plan: None,
            }),
            None,
        )
    }
    pub(crate) fn insert(&self, work: Work, target: Target, editor: u64, now: Instant) -> Instant {
        let mut s = self.0.state.lock().unwrap();
        let until = now + Duration::from_secs(2);
        let item = work.item;
        let Action::Text(text) = item.action else {
            unreachable!()
        };
        if s.status.epoch != item.epoch || !s.status.text || s.editor.is_some() {
            if s.status.epoch == item.epoch {
                s.text_pending = false;
            }
            let _ = item.reply.send(Outcome::Rejected);
            return now;
        }
        s.editor = Some(Insertion {
            offer: EditorOffer {
                epoch: item.epoch,
                sequence: item.sequence,
                generation: target.generation,
                editor,
            },
            announced: false,
            text: Some(text),
            until,
            reply: item.reply,
        });
        until
    }
    pub(crate) fn finish(&self, work: Work, outcome: Outcome) {
        if matches!(work.item.action, Action::Text(_)) {
            let mut s = self.0.state.lock().unwrap();
            if s.status.epoch == work.item.epoch {
                s.text_pending = false;
            }
        }
        let _ = work.item.reply.send(outcome);
        for tx in work.joined {
            let _ = tx.send(outcome);
        }
    }
}
#[derive(Clone, Copy)]
pub(crate) enum Step {
    Move(i16, i16),
    Scroll(i8, i8),
    Mouse(crate::MouseButton, bool),
    Click(crate::MouseButton),
    Character {
        code: u8,
        shift: Option<u8>,
        symbol: u8,
    },
}
pub(crate) struct Work {
    item: Item,
    joined: Vec<mpsc::Sender<Outcome>>,
    pub(crate) sent: usize,
    pub(crate) plan: Option<Vec<Step>>,
}
impl Work {
    pub(crate) fn action(&self) -> &Action {
        &self.item.action
    }
    pub(crate) fn alphabet(&self) -> String {
        let mut mask = self.item.symbols;
        let mut out = String::with_capacity(mask.count_ones() as usize);
        while mask != 0 {
            out.push(char::from(mask.trailing_zeros() as u8));
            mask &= mask - 1;
        }
        out
    }
    pub(crate) fn character(&self, text: &str) -> Step {
        let symbol = text.as_bytes()[self.sent];
        let index = (self.item.symbols & ((1u128 << symbol) - 1)).count_ones();
        self.plan.as_ref().unwrap()[index as usize]
    }
    pub(crate) fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.item.queued) > Duration::from_secs(5)
    }
    pub(crate) fn advance(&mut self) -> bool {
        self.sent += 1;
        if let Action::Text(text) = &self.item.action {
            return self.sent == text.len();
        }
        if let Action::Scroll(x, y) = &mut self.item.action {
            if *x != 0 {
                *x -= x.signum()
            } else {
                *y -= y.signum()
            }
            return *x == 0 && *y == 0;
        }
        true
    }
}

impl From<Button> for crate::MouseButton {
    fn from(value: Button) -> Self {
        match value {
            Button::Left => Self::Left,
            Button::Middle => Self::Middle,
            Button::Right => Self::Right,
        }
    }
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Observation {
    pub trusted: bool,
    pub held: bool,
    pub activity: bool,
    pub direct_mouse: bool,
    pub pending: bool,
}
