use super::{http::Reply, *};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{sync::mpsc::TryRecvError, vec::IntoIter};
use wdeck_input::remote::{Button, Reason, MAX_GROUPS, MAX_MOVE, MAX_SCROLL, MAX_TEXT_BYTES};

// One in-flight batch. Leave room above 60 Hz for taps and button edges,
// but cap both parsing work and the amount of text admitted in a second.
const BATCHES: usize = 100;
const BYTES: usize = 64 * 1024;
const MAX_SEQ: u64 = (1 << 53) - 1;
pub(super) const POINTER_TIMEOUT: Duration = Duration::from_millis(300);
const TEXT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    connection: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    connection: String,
    epoch: String,
    seq: u64,
    actions: Vec<Event>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Key {
    Left,
    Middle,
    Right,
}

impl From<Key> for Button {
    fn from(key: Key) -> Self {
        match key {
            Key::Left => Self::Left,
            Key::Middle => Self::Middle,
            Key::Right => Self::Right,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Event {
    Move { x: i16, y: i16 },
    Scroll { x: i16, y: i16 },
    Button { button: Key, down: bool },
    Click { button: Key },
    Text { text: String },
}

impl Input {
    fn valid(&self) -> bool {
        let mut horizontal = 0u32;
        let mut vertical = 0u32;
        (1..=MAX_GROUPS).contains(&self.actions.len())
            && self.actions.iter().all(|event| match event {
                Event::Move { x, y } => {
                    (*x != 0 || *y != 0)
                        && x.unsigned_abs().max(y.unsigned_abs()) <= MAX_MOVE as u16 / 2
                }
                Event::Scroll { x, y } => {
                    horizontal += u32::from(x.unsigned_abs());
                    vertical += u32::from(y.unsigned_abs());
                    (*x != 0 || *y != 0) && horizontal.max(vertical) <= MAX_SCROLL as u32
                }
                Event::Text { text } => {
                    self.actions.len() == 1
                        && !text.is_empty()
                        && text.len() <= MAX_TEXT_BYTES
                        && !text
                            .chars()
                            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
                }
                _ => true,
            })
    }
}

fn button_bit(key: Button) -> u8 {
    match key {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 4,
    }
}

#[derive(Default)]
struct Gesture {
    epoch: u64,
    pressed: u8,
    speed: u8,
    remainder: [i16; 2],
}

#[test]
fn slow_motion_carries_only_contiguous_same_direction_deltas() {
    let mut gesture = Gesture::default();
    let step = |x| Event::Move { x, y: 0 };
    assert!(gesture.action(step(1), 0).is_none());
    assert!(matches!(
        gesture.action(step(1), 0),
        Some(Action::Move(1, 0))
    ));
    assert!(gesture.action(step(1), 0).is_none());
    assert!(matches!(
        gesture.action(step(-2), 0),
        Some(Action::Move(-1, 0))
    ));
    for barrier in [
        Event::Click { button: Key::Left },
        Event::Scroll { x: 1, y: 0 },
        Event::Text { text: "x".into() },
    ] {
        assert!(gesture.action(step(1), 0).is_none());
        assert!(gesture.action(barrier, 0).is_some());
        assert!(gesture.action(step(1), 0).is_none());
        assert!(gesture.action(step(1), 0).is_some());
    }
}

impl Gesture {
    fn action(&mut self, event: Event, speed: u8) -> Option<Action> {
        if !matches!(event, Event::Move { .. }) {
            self.remainder = [0; 2];
        }
        match event {
            Event::Move { x, y } => {
                if self.speed != speed {
                    self.speed = speed;
                    self.remainder = [0; 2];
                }
                let scale = |delta: i16, rest: &mut i16| match speed {
                    0 => {
                        if delta != 0 && delta.signum() != rest.signum() {
                            *rest = 0
                        }
                        let sum = *rest + delta;
                        *rest = sum % 2;
                        sum / 2
                    }
                    2 => delta * 2,
                    _ => delta,
                };
                let x = scale(x, &mut self.remainder[0]);
                let y = scale(y, &mut self.remainder[1]);
                (x != 0 || y != 0).then_some(Action::Move(x, y))
            }
            Event::Scroll { x, y } => Some(Action::Scroll(x, y)),
            Event::Click { button } => Some(Action::Click(button.into())),
            Event::Button { button, down } => Some(Action::Button(button.into(), down)),
            Event::Text { text } => Some(Action::Text(text)),
        }
    }
}

pub(super) struct Owner {
    id: u64,
    seen: Instant,
    seq: u64,
    pending: Option<u64>,
    gesture: Gesture,
    window: Instant,
    batches: usize,
    bytes: usize,
}

impl Owner {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            id: (uuid::Uuid::new_v4().as_u128() as u64).max(1),
            seen: now,
            seq: 0,
            pending: None,
            gesture: Gesture::default(),
            window: now,
            batches: 0,
            bytes: 0,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.seen
            + if self.gesture.pressed == 0 {
                KEEPALIVE
            } else {
                HELD
            }
    }

    fn revoke(&mut self, sink: &dyn Sink) {
        sink.cancel(self.id);
        self.pending = None;
        self.gesture = Gesture::default();
    }

    fn state(&mut self, sink: &dyn Sink) -> Value {
        let status = sink.status(self.id);
        if status.epoch != self.gesture.epoch {
            self.gesture = Gesture {
                epoch: status.epoch,
                ..Default::default()
            };
        }
        json!({
            "connection": self.id.to_string(),
            "epoch": status.epoch.to_string(),
            "reason": match status.reason {
                Reason::Ready => "ready",
                Reason::Local => "local",
                Reason::Untrusted => "untrusted",
                Reason::Unavailable => "unavailable",
                Reason::Disabled => "disabled",
            },
            "remainingMs": status.remaining_ms,
            "pointer": status.pointer,
            "text": status.text,
        })
    }
}

type Error = &'static str;
const GONE: Error = "410 Gone";
const BAD: Error = "400 Bad Request";
const LIMIT: Error = "429 Too Many Requests";

impl Worker {
    // The route identifies the owner even when the JSON body is truncated
    // or over budget. Never clean up the new owner on behalf of an old page.
    pub(super) fn bad_input(&mut self, path: &str) {
        if self
            .owner
            .as_ref()
            .is_some_and(|o| path.strip_prefix("input/") == Some(&o.id.to_string()))
        {
            self.leave();
        }
    }

    pub(super) fn post(&mut self, path: &str, body: &[u8]) -> Result<Reply, Error> {
        match path {
            "join" => {
                serde_json::from_slice::<Empty>(body).map_err(|_| BAD)?;
                let mut connection = self.shared.connection.lock().unwrap();
                if !self.shared.open.load(Ordering::Acquire) {
                    return Err(GONE);
                }
                if connection.is_some() {
                    return Err("409 Conflict");
                }
                let owner = Owner::new();
                *connection = Some(owner.id);
                self.owner = Some(owner);
                drop(connection);
                (self.shared.notify)();
            }
            "ping" | "cancel" | "leave" => {
                let client: Client = serde_json::from_slice(body).map_err(|_| BAD)?;
                let owner = self.owner.as_mut().ok_or(GONE)?;
                if client.connection != owner.id.to_string() {
                    return Err(GONE);
                }
                if path == "leave" {
                    self.leave();
                    return Ok(Reply::empty("204 No Content"));
                }
                if path == "cancel" {
                    owner.revoke(&*self.shared.sink);
                }
                owner.seen = Instant::now();
            }
            _ => {
                let owner = self.owner.as_mut().ok_or(GONE)?;
                let id = path.strip_prefix("input/").ok_or(BAD)?;
                if id != owner.id.to_string() {
                    return Err(GONE);
                }
                let now = Instant::now();
                if now.duration_since(owner.window) >= Duration::from_secs(1) {
                    owner.window = now;
                    owner.batches = 0;
                    owner.bytes = 0;
                }
                owner.batches += 1;
                owner.bytes += body.len();
                if owner.batches > BATCHES || owner.bytes > BYTES {
                    return Err(LIMIT);
                }
                let input: Input = serde_json::from_slice(body).map_err(|_| BAD)?;
                if input.connection != id
                    || !input.valid()
                    || input.seq > MAX_SEQ
                    || input.seq != owner.seq + 1
                    || owner.pending.is_some()
                {
                    return Err(BAD);
                }
                owner.seq = input.seq;
                owner.seen = now;
                let epoch = input.epoch.parse::<u64>().map_err(|_| BAD)?;
                let text = matches!(input.actions[0], Event::Text { .. });
                owner.pending = Some(input.seq);
                let batch = Batch {
                    id: owner.id,
                    seq: input.seq,
                    epoch,
                    events: input.actions.into_iter(),
                    next: (input.seq - 1) * MAX_GROUPS as u64,
                    speed: self.shared.speed.load(Ordering::Acquire),
                    deadline: now + if text { TEXT_TIMEOUT } else { POINTER_TIMEOUT },
                    delivered: false,
                    receipt: None,
                    release: 0,
                };
                return Ok(batch.advance(self));
            }
        }
        Ok(Reply::json(
            self.owner.as_mut().unwrap().state(&*self.shared.sink),
        ))
    }
}

pub(super) struct Batch {
    id: u64,
    seq: u64,
    epoch: u64,
    events: IntoIter<Event>,
    next: u64,
    speed: u8,
    deadline: Instant,
    delivered: bool,
    receipt: Option<Receiver<Outcome>>,
    release: u8,
}

impl Batch {
    pub(super) fn next_check(&self) -> Instant {
        let now = Instant::now();
        let ms = if self.deadline.saturating_duration_since(now) > POINTER_TIMEOUT {
            8
        } else {
            1
        };
        self.deadline.min(now + Duration::from_millis(ms))
    }

    pub(super) fn abandon(&self, worker: &mut Worker) {
        if worker
            .owner
            .as_ref()
            .is_some_and(|o| o.id == self.id && o.seq == self.seq)
        {
            worker.leave();
        }
    }

    fn finish(self, worker: &mut Worker, result: Outcome) -> Reply {
        let Some(owner) = worker.owner.as_mut().filter(|o| o.id == self.id) else {
            return Reply::empty(GONE);
        };
        if owner.pending == Some(self.seq) {
            owner.pending = None;
            if result != Outcome::Sent {
                owner.revoke(&*worker.shared.sink);
            }
        }
        let mut state = owner.state(&*worker.shared.sink);
        state["seq"] = json!(self.seq);
        state["outcome"] = json!(match result {
            Outcome::Sent => "sent",
            Outcome::Rejected if !self.delivered => "rejected",
            Outcome::Partial | Outcome::Rejected => "partial",
            Outcome::Unknown => "unknown",
        });
        Reply::json(state)
    }

    pub(super) fn advance(mut self, worker: &mut Worker) -> Reply {
        loop {
            if let Some(receipt) = self.receipt.take() {
                let result = match receipt.try_recv() {
                    Ok(result) => result,
                    Err(TryRecvError::Disconnected) => Outcome::Unknown,
                    Err(TryRecvError::Empty)
                        if Instant::now() < self.deadline
                            && worker.owner.as_ref().is_some_and(|o| {
                                o.id == self.id && o.pending == Some(self.seq)
                            }) =>
                    {
                        self.receipt = Some(receipt);
                        return Reply::Pending(self);
                    }
                    Err(TryRecvError::Empty) => Outcome::Unknown,
                };
                if matches!(result, Outcome::Sent | Outcome::Partial) {
                    worker.delivered(self.id);
                }
                if result != Outcome::Sent {
                    return self.finish(worker, result);
                }
                self.delivered = true;
            }
            let Some(owner) = worker.owner.as_mut().filter(|o| o.id == self.id) else {
                return Reply::empty(GONE);
            };
            if owner.pending != Some(self.seq) {
                return self.finish(worker, Outcome::Rejected);
            }
            owner.gesture.pressed &= !self.release;
            self.release = 0;
            let Some(event) = self.events.next() else {
                return self.finish(worker, Outcome::Sent);
            };
            let status = worker.shared.sink.status(self.id);
            if self.epoch == 0
                || self.epoch != status.epoch
                || Instant::now() >= self.deadline
                || !match event {
                    Event::Text { .. } => status.text,
                    _ => status.pointer,
                }
            {
                return self.finish(worker, Outcome::Rejected);
            }
            if owner.gesture.epoch != self.epoch {
                owner.gesture = Gesture {
                    epoch: self.epoch,
                    ..Default::default()
                };
            }
            let Some(action) = owner.gesture.action(event, self.speed) else {
                continue;
            };
            if let Action::Button(key, down) = action {
                if down {
                    owner.gesture.pressed |= button_bit(key);
                } else {
                    self.release = button_bit(key);
                }
            }
            self.next += 1;
            // A multi-action batch may span a revocation even when earlier
            // actions received immediate replies.
            if !worker.watch.valid() {
                worker.shared.close();
                return Reply::empty(GONE);
            }
            let submitted = {
                let guard = worker.shared.connection.lock().unwrap();
                if *guard != Some(self.id) {
                    return Reply::empty(GONE);
                }
                worker
                    .shared
                    .sink
                    .submit(self.id, self.epoch, self.next, action)
            };
            match submitted {
                Ok(receipt) => self.receipt = Some(receipt),
                Err(result) => return self.finish(worker, result),
            }
        }
    }
}
