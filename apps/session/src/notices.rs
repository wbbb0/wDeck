use anyhow::{anyhow, bail, ensure, Result};
use crossbeam_channel::{bounded, select_biased, Receiver, Sender, TrySendError};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_protocol::{Emphasis, Field, Nav, Page, Style, Toast};

mod download;
mod feed;
pub use download::DownloadAction;

const HISTORY_LIMIT: usize = 192;
const EVENT_LIMIT: usize = 160;
const COMMAND_LIMIT: usize = 32;
const MAX_WIRE_BYTES: u64 = 24 * 1024;
const MAX_BODY_BYTES: usize = 4096;
const MAX_ACTIONS: usize = 12;
const BRIDGE_START_TIMEOUT: Duration = Duration::from_secs(4);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1850);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct SourceAction {
    pub key: String,
    pub label: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Wire {
    Ready {
        instance: String,
        owned: bool,
    },
    Notify {
        instance: String,
        id: u32,
        generation: u64,
        app_name: String,
        summary: String,
        body: String,
        timeout_ms: Option<u32>,
        actions: Vec<SourceAction>,
    },
    Closed {
        instance: String,
        id: u32,
        generation: u64,
    },
    Result {
        request: Option<u64>,
        ok: bool,
        reason: Option<String>,
    },
    Stopped,
    #[serde(skip)]
    Unavailable,
}

/// UI shortcuts report a paint revision. A routed controller press can
/// have waited in another queue while a newer paint was acknowledged.
pub(crate) enum Clear {
    Ui(u64),
    Pad(Instant),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Effect {
    List,
    Task(String),
    Gallery(String),
    Download(DownloadAction),
}

#[derive(Clone, Copy)]
struct Pending {
    request: u64,
    remove: bool,
}

struct NativeNotice {
    instance: String,
    id: u32,
    generation: u64,
    app: String,
    // First native generation of this uninterrupted, ordered action list.
    // Presentation only. Invocation always uses the current generation.
    action_generation: u64,
    actions: Vec<SourceAction>,
    deadline: Option<Instant>,
    pending: Option<Pending>,
    clear_queued: bool,
    error: Option<&'static str>,
}

impl NativeNotice {
    fn active(&self) -> bool {
        self.deadline
            .is_none_or(|deadline| Instant::now() < deadline)
    }
}

enum Source {
    Local,
    Media(Option<String>),
    Task(Option<String>),
    Download(Vec<DownloadAction>),
    System(NativeNotice),
}

struct Notice {
    toast: Toast,
    source: Source,
    workflow_failure: Option<u64>,
    received: String,
    arrival: u64,
    closed: bool,
}

pub struct Notices {
    events: Receiver<Wire>,
    _events_guard: Sender<Wire>,
    bridge: Option<Bridge>,
    live: Arc<AtomicBool>,
    instance: Option<String>,
    last_native_generation: u64,
    serial: u64,
    request: u64,
    history: VecDeque<Notice>,
    feed: feed::Feed,
}

impl Notices {
    pub(crate) fn media(&mut self, id: &str, body: String) -> Toast {
        self.store(
            "截图已保存".into(),
            body,
            Source::Media(Some(id.to_owned())),
        )
    }
    pub(crate) fn media_ids(&self) -> impl Iterator<Item = &String> {
        self.history.iter().filter_map(|n| match &n.source {
            Source::Media(Some(id)) => Some(id),
            _ => None,
        })
    }
    pub(crate) fn contains_media(&self, id: &str) -> bool {
        self.history
            .iter()
            .any(|n| matches!(&n.source,Source::Media(Some(key)) if key==id))
    }
    pub(crate) fn invalidate_media(&mut self, ids: &[String]) {
        for n in &mut self.history {
            if matches!(&n.source,Source::Media(Some(key)) if ids.contains(key)) {
                n.source = Source::Media(None);
                n.toast.thumbnail.clear();
            }
        }
    }
    pub(crate) fn media_thumbnail(&mut self, id: &str, path: String) -> Option<Toast> {
        let n = self
            .history
            .iter_mut()
            .find(|n| matches!(&n.source,Source::Media(Some(key)) if key==id))?;
        if n.toast.thumbnail == path {
            return None;
        }
        n.toast.thumbnail = path;
        Some(n.popup())
    }
    pub fn open(script: PathBuf, managed: bool) -> Self {
        let (sender, events) = bounded(EVENT_LIMIT);
        let live = Arc::new(AtomicBool::new(false));
        let bridge = if managed {
            Bridge::start(script, sender.clone(), Arc::clone(&live))
        } else {
            None
        };
        Self {
            events,
            _events_guard: sender,
            bridge,
            live,
            instance: None,
            last_native_generation: 0,
            serial: 0,
            request: 0,
            history: VecDeque::new(),
            feed: feed::Feed::default(),
        }
    }

    pub fn events(&self) -> &Receiver<Wire> {
        &self.events
    }

    pub fn owned(&self) -> bool {
        self.instance.is_some() && self.live.load(Ordering::Acquire)
    }

    pub fn shutdown(&mut self) {
        self.bridge.take();
        self.live.store(false, Ordering::Release);
        self.disconnect();
    }

    pub fn handle(&mut self, wire: Wire) -> Option<Toast> {
        match wire {
            Wire::Ready { instance, owned } => {
                if self.instance.is_none() && owned && valid_instance(&instance) {
                    self.instance = Some(instance);
                    self.last_native_generation = 0;
                }
            }
            Wire::Notify {
                instance,
                id,
                generation,
                app_name,
                summary,
                body,
                timeout_ms,
                actions,
            } => {
                if self.instance.as_deref() != Some(&instance)
                    || id == 0
                    || generation <= self.last_native_generation
                {
                    return None;
                }
                self.last_native_generation = generation;
                let app = bounded_text(&app_name, 128, false);
                let title =
                    title_or_fallback(&summary, if app.is_empty() { "系统通知" } else { &app });
                let body = bounded_text(&body, MAX_BODY_BYTES, true);
                let mut keys = HashSet::new();
                let actions = actions
                    .into_iter()
                    .take(MAX_ACTIONS)
                    .filter_map(|action| {
                        let label = bounded_text(&action.label, 160, false);
                        if label.is_empty()
                            || action.key.is_empty()
                            || action.key.len() > 128
                            || action.key.chars().any(hidden)
                            || !keys.insert(action.key.clone())
                        {
                            return None;
                        }
                        Some(SourceAction {
                            key: action.key,
                            label,
                        })
                    })
                    .collect();
                let deadline = timeout_ms.map(|timeout| {
                    Instant::now() + Duration::from_millis(u64::from(timeout.min(60_000)))
                });
                let pop = self.owned() && deadline.is_none_or(|deadline| Instant::now() < deadline);
                // Only the same sender can reuse a live ID. A progress
                // update keeps the presentation identity of its operations,
                // never the old bridge request or authorization.
                let prior =
                    self.history
                        .iter()
                        .enumerate()
                        .find_map(|(index, item)| match &item.source {
                            Source::System(old)
                                if !item.closed && old.instance == instance && old.id == id =>
                            {
                                Some((index, old))
                            }
                            _ => None,
                        });
                let action_generation = prior
                    .filter(|(_, old)| old.active() && old.actions == actions)
                    .map_or(generation, |(_, old)| old.action_generation);
                let native = NativeNotice {
                    instance,
                    id,
                    generation,
                    app,
                    action_generation,
                    actions,
                    deadline,
                    pending: None,
                    clear_queued: false,
                    error: None,
                };
                let toast = if let Some((index, _)) = prior {
                    self.history[index].source = Source::System(native);
                    self.replace(index, title, body)
                } else {
                    self.store(title, body, Source::System(native))
                };
                return pop.then_some(toast);
            }
            Wire::Closed {
                instance,
                id,
                generation,
            } => {
                if let Some(notice) = self.history.iter_mut().find(|notice| {
                    matches!(&notice.source, Source::System(native) if native.instance == instance
                        && native.id == id && native.generation == generation)
                }) {
                    notice.closed = true;
                }
            }
            Wire::Result {
                request: Some(request),
                ok,
                reason,
            } => {
                self.finish_request(request, ok, reason.as_deref());
                self.pump_clear();
            }
            Wire::Result { request: None, .. } => {}
            Wire::Stopped | Wire::Unavailable => self.disconnect(),
        }
        None
    }

    // A native close signal may arrive before the command result. Only the
    // matched success acknowledges an explicit removal from local history.
    fn finish_request(&mut self, request: u64, ok: bool, reason: Option<&str>) {
        for (index, notice) in self.history.iter_mut().enumerate() {
            let Source::System(native) = &mut notice.source else {
                continue;
            };
            let Some(pending) = native.pending.filter(|p| p.request == request) else {
                continue;
            };
            native.pending = None;
            if ok && pending.remove {
                self.remove(index);
            } else if ok {
                native.error = None;
            } else if matches!(reason, Some("stale_notification" | "source_disconnected")) {
                notice.closed = true;
                native.error = Some("来源已关闭此通知");
            } else {
                native.error = Some("来源暂时无法处理此操作");
            }
            break;
        }
    }

    fn remove(&mut self, index: usize) {
        let removed = self.history.remove(index).unwrap();
        self.feed.forget(removed.arrival);
    }

    pub(super) fn withdraw_local(&mut self, id: &str, generation: u64) -> bool {
        if let Some(index) = self.history.iter().position(|n| {
            matches!(n.source, Source::Local)
                && n.toast.id == id
                && n.toast.generation == generation
        }) {
            self.remove(index);
            true
        } else {
            false
        }
    }

    pub fn push_local(&mut self, title: &str, body: &str) -> Toast {
        let title = title_or_fallback(title, "wDeck");
        let body = bounded_text(body, MAX_BODY_BYTES, true);
        self.store(title, body, Source::Local)
    }

    /// A task toast uses its input ID only as the task backlink.
    pub fn push(&mut self, toast: Toast) -> Toast {
        let task =
            (!toast.id.is_empty() && toast.id.len() <= 4096 && !toast.id.chars().any(hidden))
                .then_some(toast.id);
        let title = title_or_fallback(&toast.title, "任务通知");
        let body = bounded_text(&toast.body, MAX_BODY_BYTES, true);
        self.store(title, body, Source::Task(task))
    }

    /// A historical notice may outlive its draft, but its action must not
    /// follow the next job that happens to occupy the same route.
    pub fn retire_task(&mut self, route: &str) -> bool {
        let mut changed = false;
        for item in &mut self.history {
            if matches!(&item.source,Source::Task(Some(task)) if task==route) {
                item.source = Source::Task(None);
                changed = true;
            }
        }
        changed
    }

    pub fn push_workflow(&mut self, toast: Toast) -> Option<Toast> {
        self.update_workflow(toast, None)
    }

    pub fn push_import_failure(&mut self, toast: Toast) -> Option<Toast> {
        let revision = toast.generation;
        self.update_workflow(toast, Some(revision))
    }

    fn update_workflow(&mut self, toast: Toast, failure: Option<u64>) -> Option<Toast> {
        let index = self.history.iter().position(
            |entry| matches!(&entry.source, Source::Task(Some(task)) if task == &toast.id),
        );
        let Some(index) = index else {
            let result = self.push(toast);
            self.history.back_mut().unwrap().workflow_failure = failure;
            return Some(result);
        };
        let title = title_or_fallback(&toast.title, "任务通知");
        let body = bounded_text(&toast.body, MAX_BODY_BYTES, true);
        let prior = &self.history[index];
        let repeated_failure = failure
            .zip(prior.workflow_failure)
            .is_some_and(|(current, displayed)| current <= displayed);
        if repeated_failure
            || (failure.is_none()
                && prior.workflow_failure.is_none()
                && prior.toast.title == title
                && prior.toast.body == body)
        {
            return None;
        }
        self.history[index].workflow_failure = failure;
        Some(self.replace(index, title, body))
    }

    fn replace(&mut self, index: usize, title: String, body: String) -> Toast {
        self.serial += 1;
        let entry = &mut self.history[index];
        entry.toast.title = title;
        entry.toast.body = body;
        entry.toast.generation = self.serial;
        entry.received = super::clock();
        entry.popup()
    }

    pub fn links_to_task(&self, route: &str) -> bool {
        self.history.iter().any(|item| {
            matches!(&item.source,
            Source::Task(Some(task)) if task == route)
        })
    }

    #[cfg(test)]
    pub fn task(&self, id: &str) -> Option<String> {
        self.get(id).and_then(|notice| match &notice.source {
            Source::Task(task) => task.clone(),
            Source::Local | Source::Media(_) | Source::System(_) | Source::Download(_) => None,
        })
    }

    /// Captured IDs remain valid for historical detail after the native notice closes.
    #[cfg(test)]
    pub fn exists(&self, id: &str, generation: u64) -> bool {
        self.get(id)
            .is_some_and(|notice| notice.toast.generation == generation)
    }

    #[cfg(test)]
    pub fn contains(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    pub fn active(&self, id: &str, generation: u64) -> bool {
        self.get(id).is_some_and(|notice| {
            notice.toast.generation == generation && notice.active(self.owned())
        })
    }

    fn get(&self, id: &str) -> Option<&Notice> {
        self.history.iter().find(|notice| notice.toast.id == id)
    }

    fn store(&mut self, title: String, body: String, source: Source) -> Toast {
        self.serial += 1;
        if self.history.len() == HISTORY_LIMIT {
            // Never evict the selected or expanded row. Prefer the oldest
            // closed, expired or detached record, then idle history.
            let index = self
                .history
                .iter()
                .enumerate()
                .filter(|(_, item)| !self.feed.protects(item.arrival))
                .min_by_key(|(_, item)| match &item.source {
                    Source::System(n) if n.pending.is_some() || n.clear_queued => 3,
                    Source::System(_) if !item.live_native(self.owned()) => 0,
                    Source::Task(None) => 0,
                    Source::Download(_) if item.closed => 0,
                    Source::Local => 1,
                    _ => 2,
                })
                .map(|(index, _)| index)
                .expect("at most two protected rows");
            self.remove(index);
        }
        let item = Notice {
            toast: Toast {
                thumbnail: String::new(),
                id: format!("notice-{}", Uuid::new_v4()),
                title,
                body,
                generation: self.serial,
            },
            arrival: self.serial,
            source,
            workflow_failure: None,
            received: super::clock(),
            closed: false,
        };
        let popup = item.popup();
        self.history.push_back(item);
        popup
    }

    fn disconnect(&mut self) {
        self.instance = None;
        for notice in &mut self.history {
            if let Source::System(native) = &mut notice.source {
                if native.pending.is_some() || native.clear_queued {
                    native.error = Some("系统通知服务已断开");
                }
                native.pending = None;
                native.clear_queued = false;
                notice.closed = true;
            }
        }
    }
}

impl Notice {
    fn popup(&self) -> Toast {
        Toast {
            title: concise_text(&self.toast.title, 100),
            body: concise_text(&self.toast.body, 240),
            ..self.toast.clone()
        }
    }

    fn active(&self, owned: bool) -> bool {
        !self.closed
            && match &self.source {
                Source::Local | Source::Task(_) | Source::Media(_) | Source::Download(_) => true,
                Source::System(native) => owned && native.active(),
            }
    }

    fn live_native(&self, owned: bool) -> bool {
        matches!(&self.source, Source::System(_)) && self.active(owned)
    }

    fn source_label(&self) -> &str {
        match &self.source {
            Source::Local => "wDeck",
            Source::Media(_) => "截图库",
            Source::Task(_) => "任务通知",
            Source::Download(_) => "下载管理",
            Source::System(native) if !native.app.is_empty() => &native.app,
            Source::System(_) => "系统通知",
        }
    }
}

fn valid_instance(instance: &str) -> bool {
    instance.len() == 36 && Uuid::parse_str(instance).is_ok_and(|id| !id.is_nil())
}

fn hidden(ch: char) -> bool {
    ch.is_control()
        || matches!(ch,
        '\u{00ad}' | '\u{061c}' | '\u{200b}' | '\u{200e}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

fn bounded_text(value: &str, bytes: usize, multiline: bool) -> String {
    let mut text = String::new();
    for ch in value.chars() {
        if hidden(ch) && !(multiline && matches!(ch, '\n' | '\t')) {
            continue;
        }
        if text.len() + ch.len_utf8() > bytes {
            break;
        }
        text.push(ch);
    }
    if multiline {
        text.trim().to_owned()
    } else {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

fn title_or_fallback(title: &str, fallback: &str) -> String {
    let title = bounded_text(title, 384, false);
    if title.is_empty() {
        fallback.to_owned()
    } else {
        title
    }
}

fn concise_text(text: &str, max_characters: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = text.chars();
    let mut preview = chars.by_ref().take(max_characters).collect::<String>();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

struct Bridge {
    commands: Sender<Value>,
    stop: Sender<()>,
    finished: Receiver<()>,
}

impl Bridge {
    fn start(script: PathBuf, events: Sender<Wire>, live: Arc<AtomicBool>) -> Option<Self> {
        let (commands, outgoing) = bounded(COMMAND_LIMIT);
        let (stop, stop_request) = bounded(1);
        let (done, finished) = bounded(1);
        thread::Builder::new()
            .name("wdeck-notifications".into())
            .spawn(move || {
                supervise(script, &events, live.clone(), outgoing, stop_request);
                live.store(false, Ordering::Release);
                let _ = events.try_send(Wire::Unavailable);
                let _ = done.try_send(());
            })
            .ok()?;
        Some(Self {
            commands,
            stop,
            finished,
        })
    }

    fn send(&self, command: Value) -> Result<()> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Full(_) => anyhow!("系统通知服务正忙"),
                TrySendError::Disconnected(_) => anyhow!("系统通知服务不可用"),
            })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
        let _ = self.finished.recv_timeout(BRIDGE_SHUTDOWN_TIMEOUT);
    }
}

fn supervise(
    script: PathBuf,
    events: &Sender<Wire>,
    live: Arc<AtomicBool>,
    commands: Receiver<Value>,
    stop: Receiver<()>,
) {
    if !matches!(stop.try_recv(), Err(crossbeam_channel::TryRecvError::Empty)) {
        return;
    }
    let Ok(script) = script.canonicalize() else {
        return;
    };
    if !fs::metadata(&script).is_ok_and(|info| info.is_file()) {
        return;
    }
    let Ok(mut child) = Command::new("/usr/bin/python3")
        .args(["-I", "-u", "-B"])
        .arg(script)
        .env_remove("LD_PRELOAD")
        .env_remove("LD_AUDIT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    if nonblocking(&input).is_err() {
        drop(input);
        finish_child(&mut child);
        return;
    }
    let (end, reader_end) = bounded(1);
    let (ready, handshake) = bounded(1);
    let event_sink = events.clone();
    let running = live.clone();
    let reader = thread::Builder::new()
        .name("wdeck-notification-events".into())
        .spawn(move || {
            read_wire(output, &event_sink, &running, &ready);
            running.store(false, Ordering::Release);
            let _ = end.try_send(());
        });
    if reader.is_err() {
        drop(input);
        finish_child(&mut child);
        return;
    }
    let startup = Instant::now();
    let mut handshaken = false;
    loop {
        select_biased! {
            recv(stop) -> _ => break,
            recv(reader_end) -> _ => break,
            recv(handshake) -> result => {
                if !matches!(result, Ok(true)) { break; }
                handshaken = true;
            }
            recv(commands) -> result => {
                let Ok(command) = result else { break; };
                if !handshaken || write_command(&mut input, command).is_err() { break; }
            }
            default(Duration::from_millis(125)) => {
                if (!handshaken && startup.elapsed() >= BRIDGE_START_TIMEOUT)
                    || child.try_wait().is_ok_and(|status| status.is_some())
                {
                    break;
                }
            }
        }
    }
    live.store(false, Ordering::Release);
    let _ = write_command(&mut input, json!({"command": "shutdown"}));
    drop(input);
    finish_child(&mut child);
}

fn read_wire(input: impl Read, events: &Sender<Wire>, live: &AtomicBool, ready: &Sender<bool>) {
    let mut input = BufReader::new(input);
    let mut handshaken = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(size) = (&mut input)
            .take(MAX_WIRE_BYTES + 1)
            .read_until(b'\n', &mut line)
        else {
            return;
        };
        if size == 0 || size as u64 > MAX_WIRE_BYTES || line.last() != Some(&b'\n') {
            return;
        }
        let Ok(wire) = serde_json::from_slice::<Wire>(&line) else {
            return;
        };
        if let Wire::Ready {
            ref instance,
            owned,
        } = wire
        {
            if handshaken || !valid_instance(instance) {
                return;
            }
            handshaken = true;
            live.store(owned, Ordering::Release);
            let _ = ready.try_send(owned);
        } else if !handshaken {
            return;
        }
        if events.try_send(wire).is_err() {
            return;
        }
    }
}

#[cfg(unix)]
fn nonblocking(input: &ChildStdin) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = input.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
fn nonblocking(_: &ChildStdin) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn write_command(input: &mut ChildStdin, command: Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&command).map_err(io::Error::other)?;
    if bytes.len() > 4095 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    bytes.push(b'\n');
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut remaining = bytes.as_slice();
    while !remaining.is_empty() {
        match input.write(remaining) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => remaining = &remaining[count..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn finish_child(child: &mut Child) {
    let exited = |child: &mut Child, timeout: Duration| {
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                _ => return false,
            }
        }
    };
    if exited(child, Duration::from_millis(1250)) {
        return;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    if exited(child, Duration::from_millis(350)) {
        return;
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTANCE: &str = "a6cf043d-2345-44d9-a59b-a5c418995b40";

    fn wire(generation: u64, summary: &str) -> Wire {
        Wire::Notify {
            instance: INSTANCE.into(),
            id: 99,
            generation,
            app_name: "Fixture".into(),
            summary: summary.into(),
            body: "Line one\n第二行\nLast line".into(),
            timeout_ms: None,
            actions: vec![SourceAction {
                key: "source:open".into(),
                label: "打开来源".into(),
            }],
        }
    }

    fn task_notice(task: &str) -> Toast {
        Toast {
            thumbnail: String::new(),
            id: task.into(),
            title: "任务完成".into(),
            body: "存档\n校验通过".into(),
            generation: 100,
        }
    }

    fn isolated() -> Notices {
        Notices::open(PathBuf::new(), false)
    }

    fn header(item: &Toast) -> String {
        format!("notices.open.{}", item.id)
    }

    fn select(n: &mut Notices, item: &Toast) {
        n.issued(1, 10);
        n.presented(1, 10, &header(item));
    }

    fn expand(n: &mut Notices, item: &Toast) {
        assert_eq!(n.action(n.serial, &header(item)).unwrap(), Effect::List);
        assert_eq!(n.page(false).notice_expanded, header(item));
    }

    fn managed() -> (Notices, Receiver<Value>) {
        let mut n = isolated();
        n.live.store(true, Ordering::Release);
        n.handle(Wire::Ready {
            instance: INSTANCE.into(),
            owned: true,
        });
        let (commands, sent) = bounded(COMMAND_LIMIT);
        let (stop, _) = bounded(1);
        let (done, finished) = bounded(1);
        done.send(()).unwrap();
        n.bridge = Some(Bridge {
            commands,
            stop,
            finished,
        });
        (n, sent)
    }

    fn result(request: u64, ok: bool) -> Wire {
        Wire::Result {
            request: Some(request),
            ok,
            reason: None,
        }
    }

    fn closed(generation: u64) -> Wire {
        Wire::Closed {
            instance: INSTANCE.into(),
            id: 99,
            generation,
        }
    }

    #[test]
    fn local_notice_has_no_task_or_native_actions_even_with_same_title() {
        let (mut n, sent) = managed();
        let title = "电量较低";
        let local = n.push_local(title, "请接入电源或保存游戏");
        assert!(n.active(&local.id, local.generation));
        assert_eq!(n.task(&local.id), None);
        let home = n.push(Toast {
            title: title.into(),
            ..task_notice("home")
        });
        let native = n.handle(wire(1, title)).unwrap();
        assert!(!n.active(&local.id, native.generation));
        assert_eq!(n.page(false).fields[2].value, "wDeck");
        expand(&mut n, &local);
        let page = n.page(true);
        assert_eq!(page.body, "请接入电源或保存游戏");
        assert_eq!(page.field("notices.close").unwrap().label, "消除");
        assert!(page.field("notices.close").unwrap().footer.is_none());
        assert!(page.field("notices.task").is_none());
        assert!(page.field("notices.action.0").is_none());
        assert!(n.action(n.serial, "notices.task").is_err());
        assert!(n.action(n.serial, "notices.action.0").is_err());
        n.action(n.serial, "notices.close").unwrap();
        assert!(!n.exists(&local.id, local.generation));
        expand(&mut n, &home);
        assert_eq!(
            n.page(true).field("notices.task").unwrap().control,
            wdeck_protocol::Control::Jump
        );
        assert_eq!(
            n.action(n.serial, "notices.task").unwrap(),
            Effect::Task("home".into())
        );
        assert!(n.active(&native.id, native.generation));
        expand(&mut n, &native);
        assert_eq!(
            n.page(true).field("notices.action.0").unwrap().control,
            wdeck_protocol::Control::Action
        );
        assert!(sent.is_empty());
    }

    #[test]
    fn local_history_keeps_sanitized_text_when_native_notifications_stop() {
        let (mut n, _) = managed();
        assert!(n.owned());
        let local = n.push_local("\u{202e}", "  一行\n\u{202e}第二行  ");
        n.shutdown();
        assert!(!n.owned());
        assert!(n.active(&local.id, local.generation));
        expand(&mut n, &local);
        let page = n.page(false);
        assert_eq!(page.fields[0].label, "wDeck");
        assert_eq!(page.body, "一行\n第二行");
    }

    #[test]
    fn only_presented_rows_advance_the_boundary_and_selection_does_not_expand() {
        let mut n = isolated();
        let older = n.push(task_notice("import:fixture"));
        let item = n.push_local("本地", "内容");
        let page = n.page(false);
        assert!(!serde_json::to_string(&page)
            .unwrap()
            .contains("import:fixture"));
        assert_eq!(page.style, Style::Feed);
        assert_eq!(page.fields[1].label, "任务完成");
        assert_eq!(page.fields[1].detail, "存档 校验通过");
        assert_eq!(page.fields[1].value, "任务通知");
        assert_eq!(page.fields[1].timestamp.len(), 5);
        for (key, nav) in [
            ("notices.dismiss", Nav::X),
            ("notices.clear", Nav::Y),
            ("notices.latest", Nav::Lt),
        ] {
            assert_eq!(page.field(key).unwrap().footer.unwrap().nav, nav);
        }
        assert!(page.field("notices.read_all").is_none());
        // Only controls were visible. Merely preparing a feed cannot consume anything.
        n.issued(1, 3);
        n.close_shelf();
        assert!(n.page(false).fields[..2].iter().all(|f| f.notice_new));
        n.issued(2, 4);
        assert!(!n.presented(1, 3, &header(&item)));
        assert!(!n.presented(2, 4, "notices.open.unknown"));
        assert!(n.presented(2, 4, &header(&item)));
        assert!(n.presented(2, 4, &header(&item)));
        let selected = n.page(false);
        assert!(selected.notice_expanded.is_empty());
        assert!(!selected.fields[0].notice_new);
        assert!(selected.fields[1].notice_new);
        n.revoke_feed(); // tab, then host switch
        assert!(!n.presented(2, 4, &header(&older)));
        n.issued(3, 5);
        assert_eq!(n.page(false), selected);
        let later = n.push_local("稍后", "来不及显示");
        n.issued(3, 6);
        assert!(!n.presented(3, 5, &header(&later)));
        n.close_shelf();
        let reopened = n.page(false);
        assert!(reopened.field(&header(&later)).unwrap().notice_new);
        assert!(!reopened.field(&header(&older)).unwrap().notice_new);
        assert!(!reopened.field(&header(&item)).unwrap().notice_new);
        assert!(!n.clear_snapshot(3, Clear::Ui(6)));
    }

    #[test]
    fn banner_promotes_one_row_and_new_arrivals_wait_for_latest() {
        let mut n = isolated();
        let a = n.push_local("甲", "正文甲");
        let b = n.push_local("乙", "正文乙");
        assert!(!n.promote(&a.id, b.generation));
        assert!(n.promote(&a.id, a.generation));
        let promoted = n.page(false);
        assert_eq!(promoted.fields[0].key, header(&a));
        assert_eq!(promoted.notice_expanded, header(&a));
        assert_eq!(promoted.notice_banner, a.generation);
        assert_eq!(promoted.cursor, header(&a));
        let wire = serde_json::to_vec(&promoted).unwrap();
        assert_eq!(serde_json::from_slice::<Page>(&wire).unwrap(), promoted);
        select(&mut n, &a);
        let c = n.push_local("丙", "正文丙");
        let feed = n.page(false);
        assert_eq!(feed.fields[0].key, header(&a));
        assert!(!feed.fields[0].notice_new);
        assert_eq!(feed.notice_banner, 0);
        assert_eq!(feed.fields[1].key, "notices.close");
        assert_eq!(feed.fields[2].key, header(&b));
        assert_eq!(feed.fields[3].key, header(&c));
        assert_eq!(feed.cursor_request, promoted.cursor_request);
        expand(&mut n, &b);
        let page = n.page(false);
        assert_eq!(page.notice_banner, 0);
        assert_eq!(page.body, "正文乙");
        assert_eq!(
            page.fields
                .iter()
                .filter(|f| f.key == "notices.close")
                .count(),
            1
        );
        n.action(n.serial, &header(&b)).unwrap();
        assert_eq!(n.page(false), page);
        expand(&mut n, &a);
        n.action(n.serial, "notices.latest").unwrap();
        let latest = n.page(false);
        assert_eq!(latest.notice_expanded, header(&a));
        assert_eq!(latest.fields[0].key, header(&c));
        assert_eq!(latest.cursor, header(&c));
        assert!(latest.cursor_request > promoted.cursor_request);
    }

    #[test]
    fn a_retired_import_does_not_retarget_old_notifications() {
        let mut n = isolated();
        let draft = "import:fixture";
        let first = n.push_workflow(task_notice(draft)).unwrap();
        expand(&mut n, &first);
        assert!(n.retire_task(draft));
        assert!(!n.retire_task(draft));
        let second = n.push_workflow(task_notice(draft)).unwrap();
        assert_ne!(first.id, second.id);
        assert!(n.task(&first.id).is_none());
        assert!(n.action(n.serial, "notices.task").is_err());
        assert_eq!(n.task(&second.id).as_deref(), Some(draft));
    }

    #[test]
    fn workflow_status_reuses_the_open_row_without_reordering_or_relighting_it() {
        let mut n = isolated();
        let initial = task_notice("import:fixture");
        let first = n.push_workflow(initial.clone()).unwrap();
        let top = n.push_local("稍后", "内容");
        expand(&mut n, &first);
        select(&mut n, &first);
        assert!(n.push_workflow(initial.clone()).is_none());
        let waiting = n
            .push_workflow(Toast {
                body: "等待密码".into(),
                ..initial
            })
            .unwrap();
        assert_eq!(waiting.id, first.id);
        assert!(!n.exists(&first.id, first.generation));
        assert_eq!(n.expanded_task(), Some("import:fixture"));
        let page = n.page(true);
        assert_eq!(page.body, "等待密码");
        assert_eq!(page.fields[0].key, header(&top));
        assert!(!page.fields[1].notice_new);
        assert_eq!(page.field("notices.task").unwrap().label, "查看详情");
        assert!(n.page(false).field("notices.task").is_none());
    }

    #[test]
    fn a_new_import_failure_attempt_reuses_history_and_refreshes_the_banner() {
        let mut n = isolated();
        let first = Toast {
            title: "导入未完成".into(),
            body: "来源或游戏库暂时不可用".into(),
            generation: 11,
            ..task_notice("import:fixture")
        };
        let popup = n.push_import_failure(first.clone()).unwrap();
        assert_eq!(n.task(&popup.id).as_deref(), Some("import:fixture"));
        assert!(n.push_import_failure(first.clone()).is_none());
        select(&mut n, &popup);
        let retry = n
            .push_import_failure(Toast {
                generation: 19,
                ..first.clone()
            })
            .unwrap();
        assert_eq!(retry.id, popup.id);
        assert!(!n.active(&popup.id, popup.generation));
        assert!(n.active(&retry.id, retry.generation));
        assert!(n.push_import_failure(first).is_none());
        assert!(!n.page(true).fields[0].notice_new);
        assert_eq!(n.history.len(), 1);
    }

    #[test]
    fn full_body_is_sent_only_for_the_expanded_header() {
        let mut n = isolated();
        let empty = n.page(false);
        assert_eq!(empty.note, "暂无通知");
        assert!(empty.fields.is_empty());
        let long = "文\n".repeat(MAX_BODY_BYTES);
        let a = n.push(Toast {
            body: long.clone(),
            ..task_notice("home")
        });
        n.push(task_notice("files"));
        let feed = n.page(false);
        assert!(feed.body.is_empty());
        assert_eq!(feed.fields[1].key, header(&a));
        assert!(feed.fields[1].detail.chars().count() <= 53);
        expand(&mut n, &a);
        let page = n.page(true);
        assert_eq!(page.body, long[..MAX_BODY_BYTES].trim());
        assert_eq!(page.field("notices.task").unwrap().label, "查看游戏库");
        assert!(serde_json::to_vec(&page).unwrap().len() < MAX_BODY_BYTES * 2);
    }

    #[test]
    fn local_history_remains_usable_without_a_native_service() {
        let mut n = isolated();
        assert!(matches!(
            n.events().try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        ));
        n.handle(Wire::Ready {
            instance: INSTANCE.into(),
            owned: false,
        });
        assert!(!n.owned());
        assert!(n.handle(wire(1, "Unmanaged")).is_none());
        let a = n.push(task_notice("import:game"));
        let b = n.push(task_notice("import:game"));
        assert_ne!(a.id, b.id);
        assert_ne!(a.generation, b.generation);
        expand(&mut n, &a);
        assert_eq!(n.page(true).body, "存档\n校验通过");
        assert_eq!(
            n.action(n.serial, "notices.task").unwrap(),
            Effect::Task("import:game".into())
        );
        n.action(n.serial, "notices.close").unwrap();
        assert!(!n.exists(&a.id, a.generation));
        assert!(n.action(n.serial, "notices.task").is_err());
        assert_eq!(n.task(&b.id).as_deref(), Some("import:game"));
    }

    #[test]
    fn closed_history_survives_id_reuse_and_capacity_pressure_while_being_read() {
        let (mut n, _) = managed();
        let a = n.handle(wire(1, "Original\u{202e} title")).unwrap();
        expand(&mut n, &a);
        n.handle(closed(1));
        let b = n.handle(wire(2, "New title")).unwrap();
        assert_ne!(a.id, b.id);
        assert!(!n.active(&a.id, a.generation));
        assert!(n.handle(wire(1, "Stale")).is_none());
        n.handle(closed(1));
        assert!(n.active(&b.id, b.generation));
        n.handle(closed(2));
        assert!(!n.active(&b.id, b.generation));
        let selected = n.push_local("正在选择", "保留");
        select(&mut n, &selected);
        for _ in 0..HISTORY_LIMIT + 20 {
            n.push(task_notice("test"));
        }
        assert_eq!(n.history.len(), HISTORY_LIMIT);
        assert!(!n.contains(&b.id));
        let page = n.page(false);
        assert!(page.field(&header(&selected)).is_some());
        assert_eq!(page.field(&header(&a)).unwrap().label, "Original title");
        assert_eq!(page.body, "Line one\n第二行\nLast line");
        assert!(page.field("notices.action.0").is_none());
        assert!(n.action(n.serial, "notices.action.0").is_err());
        assert!(n.exists(&a.id, a.generation));
        n.action(n.serial, "notices.close").unwrap();
        assert!(!n.contains(&a.id));
    }

    #[test]
    fn expired_native_actions_are_unavailable_before_a_close_event() {
        let (mut n, sent) = managed();
        let mut message = wire(1, "Timeout");
        if let Wire::Notify { timeout_ms, .. } = &mut message {
            *timeout_ms = Some(0);
        }
        assert!(n.handle(message).is_none());
        let toast = n.history[0].toast.clone();
        expand(&mut n, &toast);
        assert!(n.page(false).field("notices.action.0").is_none());
        assert!(n.action(n.serial, "notices.action.0").is_err());
        n.action(n.serial, "notices.close").unwrap();
        assert!(!n.contains(&toast.id));
        assert!(sent.is_empty());
    }

    #[test]
    fn x_dismisses_only_the_current_painted_selection() {
        let mut n = isolated();
        let open = n.push_local("展开", "");
        let other = n.push_local("折叠", "");
        let key = header(&other);
        expand(&mut n, &open);
        n.issued(1, 10);
        assert!(!n.dismiss_selected(1, 10, &key).unwrap());
        assert!(n.presented(1, 10, &header(&open)));
        assert!(!n.dismiss_selected(1, 10, &key).unwrap());
        assert!(n.presented(1, 10, ""));
        assert!(!n.dismiss_selected(1, 10, &header(&open)).unwrap());
        assert!(n.presented(1, 10, &key));
        assert!(!n.dismiss_selected(2, 10, &key).unwrap());
        assert!(!n.dismiss_selected(1, 9, &key).unwrap());
        assert!(!n.dismiss_selected(1, 10, &other.id).unwrap());
        assert!(n.dismiss_selected(1, 10, &key).unwrap());
        assert!(!n.dismiss_selected(1, 10, &key).unwrap());
        assert!(!n.contains(&other.id));
        assert_eq!(n.page(false).notice_expanded, header(&open));
        n.issued(1, 11);
        assert!(n.presented(1, 11, &header(&open)));
        assert!(n.dismiss_selected(1, 11, &header(&open)).unwrap());
        assert!(n.page(false).fields.is_empty());
    }

    #[test]
    fn queued_x_needs_an_uninterrupted_selection_but_y_keeps_the_first_paint() {
        let mut n = isolated();
        let a = header(&n.push_local("甲", ""));
        let b = header(&n.push_local("乙", ""));
        let paint = Instant::now() - Duration::from_secs(2);
        let press = paint + Duration::from_millis(10);
        let later = press + Duration::from_millis(10);
        n.issued(1, 10);
        assert!(n.dismiss_target(1, press).is_none());
        assert!(n.presented_at(1, 10, &a, paint));
        assert!(n.presented_at(1, 10, &a, later));
        assert_eq!(n.dismiss_target(1, press), Some((10, a.clone())));
        assert!(n.dismiss_target(2, press).is_none());
        assert!(n
            .dismiss_target(1, Instant::now() + Duration::from_secs(2))
            .is_none());
        assert!(n.presented_at(1, 10, &b, later));
        assert!(n.dismiss_target(1, press).is_none());
        assert!(n.presented_at(1, 10, &a, later));
        assert!(n.dismiss_target(1, press).is_none());
        assert!(n.presented_at(1, 10, "", later));
        assert!(n.dismiss_target(1, Instant::now()).is_none());
        assert!(n.clear_snapshot(1, Clear::Pad(press)));
        assert!(n.history.is_empty());
    }

    #[test]
    fn x_rejects_a_replacement_and_waits_for_native_close() {
        let (mut n, sent) = managed();
        let item = n.handle(wire(1, "第一版")).unwrap();
        let key = header(&item);
        let paint = Instant::now() - Duration::from_secs(2);
        let press = paint + Duration::from_millis(10);
        n.issued(1, 10);
        assert!(n.presented_at(1, 10, &key, paint));
        assert_eq!(n.dismiss_target(1, press), Some((10, key.clone())));
        let updated = n.handle(wire(2, "新版")).unwrap();
        assert_eq!(item.id, updated.id);
        assert!(n.dismiss_target(1, press).is_none());
        assert!(!n.dismiss_selected(1, 10, &key).unwrap());
        n.issued(1, 11);
        assert!(!n.dismiss_selected(1, 10, &key).unwrap());
        assert!(!n.dismiss_selected(1, 11, &key).unwrap());
        assert!(sent.is_empty());
        assert!(n.presented(1, 11, &key));
        assert!(n.dismiss_target(1, press).is_none());
        assert_eq!(n.dismiss_target(1, Instant::now()), Some((11, key.clone())));
        assert!(n.dismiss_selected(1, 11, &key).unwrap());
        let command = sent.try_recv().unwrap();
        assert_eq!(command["command"], "close");
        assert_eq!(command["generation"], 2);
        assert!(!n.dismiss_selected(1, 11, &key).unwrap());
        assert!(sent.is_empty());
        assert!(n.contains(&item.id));
        n.handle(result(command["request"].as_u64().unwrap(), true));
        assert!(!n.contains(&item.id));
    }

    #[test]
    fn y_clears_the_pressed_snapshot_once_and_never_invokes_or_cancels() {
        let (mut n, sent) = managed();
        n.push_local("本地", "历史");
        n.push(task_notice("import:fixture"));
        let native = n.handle(wire(1, "Native")).unwrap();
        expand(&mut n, &native);
        n.issued(4, 55);
        assert!(!n.clear_snapshot(4, Clear::Ui(55)));
        assert!(n.presented(4, 55, &header(&native)));
        let later = n.push_local("稍后到达", "保留");
        n.issued(4, 56);
        assert!(!n.clear_snapshot(4, Clear::Ui(56)));
        assert!(sent.is_empty());
        assert!(!n.clear_snapshot(3, Clear::Ui(55)));
        assert!(!n.clear_snapshot(4, Clear::Ui(54)));
        assert!(n.clear_snapshot(4, Clear::Ui(55)));
        assert!(!n.clear_snapshot(4, Clear::Ui(55)));
        assert!(!n.links_to_task("import:fixture"));
        let command = sent.try_recv().unwrap();
        assert_eq!(command["command"], "close");
        assert_eq!(command["generation"], 1);
        assert!(command.get("key").is_none());
        assert!(sent.is_empty());
        assert_eq!(n.history.len(), 2);
        assert!(n.page(false).field("notices.close").unwrap().disabled);
        n.handle(closed(1));
        assert!(n.contains(&native.id));
        n.handle(result(999, true));
        assert!(n.contains(&native.id));
        n.handle(result(command["request"].as_u64().unwrap(), true));
        assert!(!n.contains(&native.id));
        assert!(n.contains(&later.id));
        assert!(n.page(false).notice_expanded.is_empty());
    }

    #[test]
    fn a_queued_pad_clear_cannot_reach_a_later_paint_or_replacement() {
        let (mut n, sent) = managed();
        let old = n.push_local("旧消息", "");
        let first = n.handle(wire(1, "旧操作")).unwrap();
        n.issued(4, 55);
        let before = Instant::now() - Duration::from_secs(2);
        assert!(n.presented_at(4, 55, "", before));
        let press = before + Duration::from_millis(100);
        let late = n.push_local("稍后到达", "");
        let updated = n.handle(wire(2, "新操作")).unwrap();
        assert_eq!(first.id, updated.id);
        n.issued(4, 56);
        assert!(n.presented_at(4, 56, "", press + Duration::from_millis(5)));
        assert!(!n.presented(4, 55, ""));
        assert!(!n.clear_snapshot(4, Clear::Ui(55)));
        assert!(!n.clear_snapshot(5, Clear::Pad(press)));
        assert!(!n.clear_snapshot(4, Clear::Pad(before - Duration::from_millis(1))));
        assert!(n.clear_snapshot(4, Clear::Pad(press)));
        assert!(!n.clear_snapshot(4, Clear::Pad(press)));
        assert!(!n.contains(&old.id));
        assert!(n.contains(&late.id));
        assert!(n.active(&updated.id, updated.generation));
        assert!(sent.is_empty());
        n.revoke_feed();
        assert!(!n.clear_snapshot(4, Clear::Pad(Instant::now())));
    }

    #[test]
    fn the_last_painted_snapshot_survives_a_burst_but_not_a_new_paint() {
        let mut n = isolated();
        let a = n.push_local("甲", "历史");
        select(&mut n, &a);
        for revision in 11..75 {
            n.push_local("稍后", "保留");
            n.issued(1, revision);
        }
        assert!(n.clear_snapshot(1, Clear::Ui(10)));
        assert_eq!(n.history.len(), 64);
        assert!(!n.contains(&a.id));
        assert!(n.presented(1, 74, ""));
        assert!(!n.issued_here(1, 73));
        n.close_shelf();
        assert!(n.page(false).fields.iter().all(|f| !f.notice_new));
    }

    #[test]
    fn native_action_identity_tracks_the_ordered_operations_without_exposing_keys() {
        fn update(n: &mut Notices, generation: u64, actions: &[(&str, &str)]) -> Toast {
            let mut message = wire(generation, "Transfer");
            if let Wire::Notify {
                actions: list,
                body,
                ..
            } = &mut message
            {
                *body = format!("Progress {generation}");
                *list = actions
                    .iter()
                    .map(|&(key, label)| SourceAction {
                        key: key.into(),
                        label: label.into(),
                    })
                    .collect();
            }
            n.handle(message).unwrap()
        }

        fn identity(n: &Notices) -> u64 {
            let page = n.page(false);
            assert!(!serde_json::to_string(&page).unwrap().contains("private:"));
            let first = page.field("notices.action.0").unwrap().edit_generation;
            assert_ne!(first, 0);
            assert_eq!(
                page.field("notices.action.1").unwrap().edit_generation,
                first
            );
            first
        }

        let (mut n, sent) = managed();
        let a = ("private:pause", "暂停");
        let b = ("private:stop", "停止");
        let same_label = ("private:cancel", "暂停");
        let first = update(&mut n, 1, &[a, b]);
        expand(&mut n, &first);
        let initial = identity(&n);
        let progress = update(&mut n, 2, &[a, b]);
        assert_eq!(first.id, progress.id);
        assert_eq!(identity(&n), initial);
        n.push_local("新通知", "另一项任务");
        assert_eq!(identity(&n), initial);
        let before = n.page(false);
        update(&mut n, 3, &[same_label, b]);
        let changed = identity(&n);
        assert_ne!(changed, initial);
        assert!(n.action(before.revision, "notices.action.0").is_err());
        assert!(sent.is_empty());
        update(&mut n, 4, &[b, same_label]);
        let reordered = identity(&n);
        assert_ne!(reordered, changed);
        update(&mut n, 5, &[b, ("private:cancel", "取消")]);
        let renamed = identity(&n);
        assert_ne!(renamed, reordered);
        update(&mut n, 6, &[]);
        assert!(n.page(false).field("notices.action.0").is_none());
        update(&mut n, 7, &[a, b]);
        assert_ne!(identity(&n), initial);
        assert_eq!(n.page(false).notice_expanded, header(&first));
        n.action(n.serial, "notices.action.0").unwrap();
        let invoke = sent.try_recv().unwrap();
        assert_eq!(invoke["key"], "private:pause");
        assert_eq!(invoke["generation"], 7);
    }

    #[test]
    fn a_live_replacement_retires_both_action_and_close_capabilities() {
        let (mut n, sent) = managed();
        let first = n.handle(wire(1, "Same title")).unwrap();
        expand(&mut n, &first);
        select(&mut n, &first);
        let prior = n.page(false);
        n.action(prior.revision, "notices.action.0").unwrap();
        let invoke = sent.try_recv().unwrap();
        assert_eq!(invoke["key"], "source:open");
        let mut replacement = wire(2, "Same title");
        if let Wire::Notify { actions, .. } = &mut replacement {
            actions[0].key = "different-action".into();
        }
        let second = n.handle(replacement).unwrap();
        assert_eq!(second.id, first.id);
        assert_ne!(second.generation, first.generation);
        assert_eq!(n.history.len(), 1);
        assert!(!n.page(false).fields[0].notice_new);
        assert!(!n.promote(&first.id, first.generation));
        assert!(n.action(prior.revision, "notices.action.0").is_err());
        assert!(n.clear_snapshot(1, Clear::Ui(10)));
        assert!(sent.is_empty());
        n.handle(result(invoke["request"].as_u64().unwrap(), false));
        assert!(n.page(false).error.is_empty());
        n.issued(1, 11);
        assert!(n.presented(1, 11, &header(&second)));
        assert!(n.clear_snapshot(1, Clear::Ui(11)));
        let close = sent.try_recv().unwrap();
        assert_eq!(close["generation"], 2);
        let third = n.handle(wire(3, "Updated")).unwrap();
        n.handle(closed(2));
        n.handle(result(close["request"].as_u64().unwrap(), true));
        assert!(n.active(&third.id, third.generation));
        assert!(n.page(false).error.is_empty());
        assert!(sent.is_empty());
    }

    #[test]
    fn disconnect_retires_requests_and_a_fresh_instance_can_restart_its_sequence() {
        let (mut n, sent) = managed();
        let old = n.handle(wire(100, "旧服务")).unwrap();
        expand(&mut n, &old);
        n.action(n.serial, "notices.close").unwrap();
        let close = sent.try_recv().unwrap();
        n.handle(Wire::Unavailable);
        assert!(!n.page(false).error.is_empty());
        let fresh = Uuid::new_v4().to_string();
        n.handle(Wire::Ready {
            instance: fresh.clone(),
            owned: true,
        });
        let mut message = wire(1, "新服务");
        if let Wire::Notify { instance, .. } = &mut message {
            *instance = fresh;
        }
        let current = n.handle(message).unwrap();
        n.handle(result(close["request"].as_u64().unwrap(), true));
        n.handle(closed(100));
        assert!(n.contains(&old.id));
        assert!(n.active(&current.id, current.generation));
        assert!(n.handle(wire(101, "旧服务迟到")).is_none());
    }

    #[test]
    fn y_waits_for_a_pending_invoke_and_close_failure_remains_actionable() {
        let (mut n, sent) = managed();
        let item = n.handle(wire(1, "Native")).unwrap();
        expand(&mut n, &item);
        n.action(n.serial, "notices.action.0").unwrap();
        let invoke = sent.try_recv().unwrap();
        n.issued(1, 7);
        assert!(n.presented(1, 7, &header(&item)));
        assert!(n.page(false).field("notices.dismiss").unwrap().disabled);
        assert!(!n.dismiss_selected(1, 7, &header(&item)).unwrap());
        assert!(n.clear_snapshot(1, Clear::Ui(7)));
        assert!(sent.is_empty());
        n.handle(result(invoke["request"].as_u64().unwrap(), true));
        let close = sent.try_recv().unwrap();
        assert_eq!(close["command"], "close");
        assert!(n.page(false).field("notices.clear").unwrap().disabled);
        n.handle(result(invoke["request"].as_u64().unwrap(), true));
        assert!(n.contains(&item.id));
        n.handle(result(close["request"].as_u64().unwrap(), false));
        let page = n.page(false);
        assert!(!page.error.is_empty());
        assert!(page.accepts(page.revision, "notices.close", ""));
        assert!(page.accepts(page.revision, "notices.dismiss", &header(&item)));
        assert!(page.accepts(page.revision, "notices.clear", ""));
        assert!(!n.clear_snapshot(1, Clear::Ui(7)));
        assert!(sent.is_empty());
    }

    #[test]
    fn native_action_limit_and_clear_queue_remain_bounded() {
        let (mut n, sent) = managed();
        let mut message = wire(1, "Many actions");
        if let Wire::Notify { actions, .. } = &mut message {
            *actions = (0..MAX_ACTIONS + 4)
                .map(|index| SourceAction {
                    key: format!("private-{index}"),
                    label: format!("Action {index}"),
                })
                .collect();
        }
        let item = n.handle(message).unwrap();
        expand(&mut n, &item);
        let page = n.page(false);
        assert_eq!(
            page.fields
                .iter()
                .filter(|f| f.key.starts_with("notices.action."))
                .count(),
            MAX_ACTIONS
        );
        assert!(!serde_json::to_string(&page).unwrap().contains("private-"));
        assert!(n.action(n.serial, "notices.action.12").is_err());
        let total = COMMAND_LIMIT + 7;
        for index in 1..total {
            let mut message = wire(index as u64 + 1, "More");
            if let Wire::Notify { id, .. } = &mut message {
                *id = index as u32;
            }
            n.handle(message);
        }
        n.issued(1, 7);
        assert!(n.presented(1, 7, ""));
        assert!(n.clear_snapshot(1, Clear::Ui(7)));
        assert_eq!(sent.len(), COMMAND_LIMIT);
        let mut ids = HashSet::new();
        for _ in 0..total {
            let command = sent.try_recv().unwrap();
            assert_eq!(command["command"], "close");
            assert!(ids.insert(command["id"].as_u64().unwrap()));
            n.handle(result(command["request"].as_u64().unwrap(), true));
        }
        assert!(n.history.is_empty());
        assert!(sent.is_empty());
    }

    #[test]
    fn reader_rejects_bad_handshake_or_oversized_frames_and_never_waits_on_a_full_queue() {
        let (tx, rx) = bounded(1);
        let (ready, first) = bounded(1);
        let live = AtomicBool::new(false);
        let stream =
            format!("{{\"event\":\"ready\",\"instance\":\"{INSTANCE}\",\"owned\":true}}\n");
        read_wire(format!("{stream}{stream}").as_bytes(), &tx, &live, &ready);
        assert!(matches!(first.try_recv(), Ok(true)));
        assert!(matches!(rx.try_recv(), Ok(Wire::Ready { owned: true, .. })));
        let length = usize::try_from(MAX_WIRE_BYTES).unwrap();
        let (tx, rx) = bounded(1);
        read_wire(
            format!("{stream}{}\n", "x".repeat(length)).as_bytes(),
            &tx,
            &live,
            &ready,
        );
        assert!(matches!(rx.try_recv(), Ok(Wire::Ready { .. })));
        assert!(rx.try_recv().is_err());
        let (tx, rx) = bounded(1);
        read_wire(
            format!("{stream}{{\"event\":\"stopped\"}}\n").as_bytes(),
            &tx,
            &live,
            &ready,
        );
        assert!(matches!(rx.try_recv(), Ok(Wire::Ready { .. })));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn private_child_receives_only_verified_actions_and_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("notification_fixture.py");
        let command_log = directory.path().join("commands.jsonl");
        let path = serde_json::to_string(&command_log).unwrap();
        fs::write(
            &script,
            format!(
                r#"
import json
import sys

instance = "{INSTANCE}"
print(json.dumps(dict(event="ready", instance=instance, owned=True)), flush=True)
print(json.dumps(dict(event="notify", instance=instance, id=41, generation=8,
    app_name="Fixture", summary="Requested", body="Full\nbody", timeout_ms=None,
    actions=[dict(key="internal-key", label="View source")])), flush=True)
fail_close = True
for line in sys.stdin:
    message = json.loads(line)
    with open({path}, "a", encoding="utf8") as log:
        print(line.strip(), file=log)
    if message["command"] == "shutdown":
        print(json.dumps(dict(event="stopped")), flush=True)
        break
    if message["command"] == "close":
        if fail_close:
            fail_close = False
            print(json.dumps(dict(event="result", request=message["request"], ok=False)), flush=True)
            continue
        print(json.dumps(dict(event="closed", instance=instance, id=41, generation=8)), flush=True)
    print(json.dumps(dict(event="result", request=message["request"], ok=True)), flush=True)
"#
            ),
        )
        .unwrap();
        let mut notices = Notices::open(script, true);
        let ready = notices
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(ready, Wire::Ready { owned: true, .. }));
        notices.handle(ready);
        assert!(notices.owned());
        let wire = notices
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let toast = notices.handle(wire).unwrap();
        expand(&mut notices, &toast);
        let id = toast.id.as_str();
        assert!(notices
            .action(notices.serial, "notices.action.internal-key")
            .is_err());
        assert!(notices.action(notices.serial, "notices.action.9").is_err());
        assert_eq!(
            notices.action(notices.serial, "notices.action.0").unwrap(),
            Effect::List
        );
        assert!(notices.action(notices.serial, "notices.action.0").is_err());
        let result = notices
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(result, Wire::Result { ok: true, .. }));
        notices.handle(result.clone());
        notices.handle(result);
        assert_eq!(notices.page(false).notice_expanded, header(&toast));
        assert!(notices.contains(id));
        let next = |notices: &mut Notices| {
            let event = notices
                .events()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            notices.handle(event);
        };
        notices.action(notices.serial, "notices.close").unwrap();
        assert!(notices.action(notices.serial, "notices.close").is_err());
        assert!(
            notices
                .page(false)
                .fields
                .iter()
                .filter(|field| field.key.starts_with("notices.action.")
                    || field.key == "notices.close")
                .all(|field| field.disabled)
        );
        next(&mut notices);
        assert!(notices.contains(id));
        assert!(!notices.page(false).error.is_empty());
        notices.action(notices.serial, "notices.close").unwrap();
        next(&mut notices);
        assert!(notices.contains(id));
        assert!(notices.action(notices.serial, "notices.close").is_err());
        next(&mut notices);
        assert!(!notices.contains(id));
        notices.shutdown();
        assert!(!notices.owned());
        let commands = fs::read_to_string(command_log).unwrap();
        let commands = commands
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(commands.len(), 4);
        assert_eq!(commands[0]["instance"], INSTANCE);
        assert_eq!(commands[0]["id"], 41);
        assert_eq!(commands[0]["generation"], 8);
        assert_eq!(commands[0]["key"], "internal-key");
        assert_eq!(commands[1]["command"], "close");
        assert_eq!(commands[2]["command"], "close");
        assert_eq!(commands[3]["command"], "shutdown");
    }

    #[test]
    #[ignore = "requires dbus-run-session and WDECK_TEST_NOTICE_SCRIPT"]
    fn reads_actions_and_releases_the_bus_with_the_packaged_daemon() {
        let script = PathBuf::from(std::env::var_os("WDECK_TEST_NOTICE_SCRIPT").unwrap());
        // Re-exec on a new bus so this test never acquires the application's desktop bus name.
        if std::env::var_os("WDECK_TEST_NOTICE_PRIVATE_BUS").is_none() {
            let test = std::thread::current().name().unwrap().to_owned();
            let result = Command::new("/usr/bin/dbus-run-session")
                .arg("--")
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--ignored", "--nocapture"])
                .env("WDECK_TEST_NOTICE_PRIVATE_BUS", "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            // libtest also exits zero for a stale filter that matched no tests.
            assert!(String::from_utf8_lossy(&result.stdout).contains("wdeck-bus-roundtrip-ok"));
            return;
        }
        let mut notices = Notices::open(script, true);
        let ready = notices
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(ready, Wire::Ready { owned: true, .. }));
        notices.handle(ready);
        let source = r#"
import dbus
import sys
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
name = "org.freedesktop.Notifications"
path = "/org/freedesktop/Notifications"
loop = GLib.MainLoop()
seen = []
def action(identity, key):
    seen.append((int(identity), str(key)))
    loop.quit()
bus.add_signal_receiver(action, signal_name="ActionInvoked", dbus_interface=name, path=path)
server = dbus.Interface(bus.get_object(name, path), name)
identity = server.Notify("Fixture", 0, "", "Private fixture", "Full body",
    ["source-key", "Open fixture"], dbus.Dictionary({}, signature="sv"), 0)
GLib.timeout_add(4000, lambda: (loop.quit(), False)[1])
loop.run()
sys.exit(0 if seen == [(int(identity), "source-key")] else 1)
"#;
        let mut requester = Command::new("/usr/bin/python3")
            .args(["-I", "-B", "-c", source])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let wire = notices
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let toast = notices.handle(wire).unwrap();
        assert_eq!(toast.title, "Private fixture");
        expand(&mut notices, &toast);
        notices.action(notices.serial, "notices.action.0").unwrap();
        assert!(requester.wait().unwrap().success());
        notices.shutdown();
        assert!(Command::new("/usr/bin/python3").args(["-I", "-B", "-c",
            "import dbus,sys;sys.exit(int(dbus.SessionBus().name_has_owner('org.freedesktop.Notifications')))"])
            .status().unwrap().success());
        println!("wdeck-bus-roundtrip-ok");
    }
}
