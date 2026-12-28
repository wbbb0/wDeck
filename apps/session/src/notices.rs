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

const HISTORY_LIMIT: usize = 192;
const EVENT_LIMIT: usize = 160;
const COMMAND_LIMIT: usize = 32;
const MAX_WIRE_BYTES: u64 = 24 * 1024;
const MAX_BODY_BYTES: usize = 4096;
const MAX_ACTIONS: usize = 12;
const BRIDGE_START_TIMEOUT: Duration = Duration::from_secs(4);
const BRIDGE_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1850);

#[derive(Clone, Debug, Deserialize)]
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Effect {
    List,
    Detail(String),
    Task(String),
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
    actions: Vec<SourceAction>,
    deadline: Option<Instant>,
    pending: Option<Pending>,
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
    Task(Option<String>),
    System(NativeNotice),
}

struct Notice {
    toast: Toast,
    source: Source,
    workflow_failure: Option<u64>,
    received: String,
    read: bool,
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
    pinned: Option<String>,
}

impl Notices {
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
            pinned: None,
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
                for notice in &mut self.history {
                    if matches!(&notice.source, Source::System(native) if native.instance == instance && native.id == id)
                    {
                        notice.closed = true;
                        notice.read = true;
                    }
                }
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
                let native = NativeNotice {
                    instance,
                    id,
                    generation,
                    app,
                    actions,
                    deadline,
                    pending: None,
                    error: None,
                };
                let toast = self.store(title, body, Source::System(native));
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
        if self.pinned.as_deref() == Some(&self.history[index].toast.id) {
            self.pinned = None;
        }
        self.history.remove(index);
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
        self.serial = self.serial.wrapping_add(1).max(1);
        let mut entry = self.history.remove(index).unwrap();
        entry.toast.title = title;
        entry.toast.body = body;
        entry.toast.generation = self.serial;
        entry.workflow_failure = failure;
        entry.received = super::clock();
        entry.read = false;
        let popup = Toast {
            title: concise_text(&entry.toast.title, 100),
            body: concise_text(&entry.toast.body, 240),
            ..entry.toast.clone()
        };
        self.history.push_back(entry);
        Some(popup)
    }

    pub fn links_to_task(&self, route: &str) -> bool {
        self.history.iter().any(|item| {
            matches!(&item.source,
            Source::Task(Some(task)) if task == route)
        })
    }

    pub fn task(&self, id: &str) -> Option<String> {
        self.get(id).and_then(|notice| match &notice.source {
            Source::Task(task) => task.clone(),
            Source::Local | Source::System(_) => None,
        })
    }

    /// Match the acknowledgement before handle() retires its request. A
    /// source can close the native notification before acknowledging it.
    pub fn action_succeeded(&self, id: &str, wire: &Wire) -> bool {
        let Wire::Result {
            request: Some(request),
            ok: true,
            ..
        } = wire
        else {
            return false;
        };
        self.get(id).is_some_and(|notice| matches!(&notice.source,
            Source::System(native) if native.pending.is_some_and(|p| !p.remove && p.request == *request)))
    }

    /// Captured IDs remain valid for historical detail after the native notice closes.
    #[cfg(test)]
    pub fn exists(&self, id: &str, generation: u64) -> bool {
        self.get(id)
            .is_some_and(|notice| notice.toast.generation == generation)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    pub fn active(&self, id: &str, generation: u64) -> bool {
        self.get(id).is_some_and(|notice| {
            notice.toast.generation == generation
                && !notice.closed
                && match &notice.source {
                    Source::Local | Source::Task(_) => true,
                    Source::System(native) => self.owned() && native.active(),
                }
        })
    }

    pub fn unread(&self) -> usize {
        self.history.iter().filter(|notice| !notice.read).count()
    }

    pub fn page(&mut self, detail: Option<&str>, task_live: bool) -> Page {
        self.pinned = detail
            .filter(|id| self.get(id).is_some())
            .map(str::to_owned);
        if let Some(id) = detail {
            if let Some(notice) = self.history.iter_mut().find(|notice| notice.toast.id == id) {
                notice.read = true;
            }
            return self.detail_page(id, task_live);
        }
        let mut page = Page::new("notices", "通知").style(Style::Feed);
        if self.history.is_empty() {
            return page.note("暂无通知");
        }
        for notice in self.history.iter().rev() {
            let mut field = Field::new(
                format!("notices.open.{}", notice.toast.id),
                &notice.toast.title,
            )
            .value(notice.source_label())
            .note(concise_text(&notice.toast.body, 52))
            .action();
            field.timestamp = notice.received.clone();
            field.unread = !notice.read;
            page.push(field);
        }
        if self.unread() > 0 {
            page.push(
                Field::new("notices.read_all", "全部已读")
                    .action()
                    .footer(Nav::X, Emphasis::Normal),
            );
        }
        page
    }

    pub fn action(&mut self, detail: Option<&str>, key: &str) -> Result<Effect> {
        if detail.is_none() {
            if key == "notices.read_all" {
                for notice in &mut self.history {
                    notice.read = true;
                }
                return Ok(Effect::List);
            }
            let id = key
                .strip_prefix("notices.open.")
                .ok_or_else(|| anyhow!("通知操作不可用"))?;
            let notice = self
                .history
                .iter_mut()
                .find(|notice| notice.toast.id == id)
                .ok_or_else(|| anyhow!("这条通知已不在历史中"))?;
            notice.read = true;
            self.pinned = Some(id.to_owned());
            return Ok(Effect::Detail(id.to_owned()));
        }
        let id = detail.ok_or_else(|| anyhow!("通知操作不可用"))?;
        let index = self
            .history
            .iter()
            .position(|notice| notice.toast.id == id)
            .ok_or_else(|| anyhow!("这条通知已不在历史中"))?;
        let notice = &self.history[index];
        if key == "notices.task" {
            return Ok(Effect::Task(
                self.task(id).ok_or_else(|| anyhow!("通知没有关联任务"))?,
            ));
        }
        if let Source::System(native) = &notice.source {
            ensure!(native.pending.is_none(), "正在等待通知来源处理");
        }
        if key == "notices.close" && !notice.live_native(self.owned()) {
            self.remove(index);
            return Ok(Effect::List);
        }
        let Source::System(native) = &notice.source else {
            bail!("通知操作不可用")
        };
        ensure!(
            !notice.closed && self.owned() && native.active(),
            "来源已关闭此通知"
        );
        let action = if key == "notices.close" {
            None
        } else {
            let action = key
                .strip_prefix("notices.action.")
                .and_then(|value| value.parse::<usize>().ok())
                .and_then(|index| native.actions.get(index))
                .ok_or_else(|| anyhow!("通知操作不可用"))?;
            Some(action.key.as_str())
        };
        let request = self
            .request
            .checked_add(1)
            .ok_or_else(|| anyhow!("通知操作不可用"))?;
        let mut command = json!({
            "command":if action.is_some() { "invoke" } else { "close" },
            "instance":native.instance,"id":native.id,"generation":native.generation,"request":request,
        });
        if let Some(action) = action {
            command["key"] = json!(action);
        }
        self.bridge
            .as_ref()
            .ok_or_else(|| anyhow!("系统通知服务不可用"))?
            .send(command)?;
        self.request = request;
        let remove = action.is_none();
        let notice = &mut self.history[index];
        if let Source::System(native) = &mut notice.source {
            native.pending = Some(Pending { request, remove });
            native.error = None;
            notice.read = true;
        }
        Ok(Effect::Detail(id.to_owned()))
    }

    fn get(&self, id: &str) -> Option<&Notice> {
        self.history.iter().find(|notice| notice.toast.id == id)
    }

    fn store(&mut self, title: String, body: String, source: Source) -> Toast {
        self.serial = self.serial.wrapping_add(1).max(1);
        let id = format!("notice-{}", Uuid::new_v4());
        let original = Toast {
            id,
            title,
            body,
            generation: self.serial,
        };
        let toast = Toast {
            title: concise_text(&original.title, 100),
            body: concise_text(&original.body, 240),
            ..original.clone()
        };
        if self.history.len() >= HISTORY_LIMIT {
            let evict = self
                .history
                .iter()
                .position(|notice| {
                    self.pinned.as_deref() != Some(&notice.toast.id)
                        && (notice.read || notice.closed)
                })
                .or_else(|| {
                    self.history
                        .iter()
                        .position(|notice| self.pinned.as_deref() != Some(&notice.toast.id))
                });
            if let Some(index) = evict {
                self.history.remove(index);
            }
        }
        self.history.push_back(Notice {
            toast: original,
            source,
            workflow_failure: None,
            received: super::clock(),
            read: false,
            closed: false,
        });
        toast
    }

    fn disconnect(&mut self) {
        self.instance = None;
        for notice in &mut self.history {
            if let Source::System(native) = &mut notice.source {
                native.pending = None;
                notice.closed = true;
            }
        }
    }

    fn detail_page(&self, id: &str, task_live: bool) -> Page {
        let Some(notice) = self.get(id) else {
            return Page::new("notices.detail", "通知详情")
                .style(Style::Reader)
                .note("这条通知已不在历史中。");
        };
        let mut page = Page::new(format!("notices.detail.{id}"), &notice.toast.title)
            .style(Style::Reader)
            .note(format!("{} · {}", notice.source_label(), notice.received));
        page.body = notice.toast.body.clone();
        let mut pending = false;
        match &notice.source {
            Source::Task(Some(task)) if task_live => {
                let label = match task.as_str() {
                    "home" => "查看游戏库",
                    "files" => "打开文件管理",
                    id if id.starts_with("import:") => "查看导入任务",
                    _ => "查看任务",
                };
                page.push(Field::new("notices.task", label).action());
            }
            Source::Local | Source::Task(_) => {}
            Source::System(native) => {
                pending = native.pending.is_some();
                if let Some(error) = native.error {
                    page.error = error.to_owned();
                }
                if notice.live_native(self.owned()) {
                    for (index, action) in native.actions.iter().enumerate() {
                        page.push(
                            Field::new(format!("notices.action.{index}"), &action.label)
                                .action()
                                .off(pending),
                        );
                    }
                }
            }
        }
        page.push(
            Field::new("notices.close", "移除")
                .action()
                .footer(Nav::X, Emphasis::Normal)
                .off(pending),
        );
        page
    }
}

impl Notice {
    fn live_native(&self, owned: bool) -> bool {
        owned && !self.closed && matches!(&self.source, Source::System(native) if native.active())
    }

    fn source_label(&self) -> &str {
        match &self.source {
            Source::Local => "wDeck",
            Source::Task(_) => "任务通知",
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
            id: task.into(),
            title: "任务完成".into(),
            body: "存档\n校验通过".into(),
            generation: 100,
        }
    }

    fn isolated() -> Notices {
        Notices::open(PathBuf::new(), false)
    }

    #[test]
    fn local_notice_has_no_task_or_native_actions_even_with_same_title() {
        let mut notices = isolated();
        let title = "电量较低";
        let local = notices.push_local(title, "请接入电源或保存游戏");
        assert!(notices.active(&local.id, local.generation));
        assert_eq!(notices.task(&local.id), None);
        let home = notices.push(Toast {
            title: title.into(),
            ..task_notice("home")
        });
        notices.live.store(true, Ordering::Release);
        notices.handle(Wire::Ready {
            instance: INSTANCE.into(),
            owned: true,
        });
        let native = notices.handle(wire(1, title)).unwrap();
        assert!(!notices.active(&local.id, native.generation));
        assert_eq!(notices.unread(), 3);
        let feed = notices.page(None, false);
        assert_eq!(feed.fields[2].value, "wDeck");
        assert!(feed.fields[2].unread);
        let reader = notices.page(Some(&local.id), true);
        assert_eq!(reader.title, title);
        assert_eq!(reader.body, "请接入电源或保存游戏");
        assert_eq!(reader.fields.len(), 1);
        assert_eq!(reader.fields[0].key, "notices.close");
        assert!(notices.action(Some(&local.id), "notices.task").is_err());
        assert!(notices.action(Some(&local.id), "notices.action.0").is_err());
        assert_eq!(notices.unread(), 2);
        assert!(!notices.page(None, false).fields[2].unread);
        assert_eq!(
            notices.action(Some(&local.id), "notices.close").unwrap(),
            Effect::List
        );
        assert!(!notices.exists(&local.id, local.generation));
        assert_eq!(notices.unread(), 2);
        assert_eq!(
            notices.action(Some(&home.id), "notices.task").unwrap(),
            Effect::Task("home".into())
        );
        assert!(notices.active(&native.id, native.generation));
        let system = notices.page(Some(&native.id), true);
        assert_eq!(system.fields[0].key, "notices.action.0");
    }

    #[test]
    fn local_history_keeps_sanitized_text_when_native_notifications_stop() {
        let mut notices = isolated();
        notices.live.store(true, Ordering::Release);
        notices.handle(Wire::Ready {
            instance: INSTANCE.into(),
            owned: true,
        });
        assert!(notices.owned());
        let local = notices.push_local("\u{202e}", "  一行\n\u{202e}第二行  ");
        notices.shutdown();
        assert!(!notices.owned());
        assert!(notices.active(&local.id, local.generation));
        let page = notices.page(Some(&local.id), false);
        assert_eq!(page.title, "wDeck");
        assert_eq!(page.body, "一行\n第二行");
        assert_eq!(notices.unread(), 0);
    }

    #[test]
    fn feed_shows_title_and_preview_and_opening_marks_it_read() {
        let mut notices = isolated();
        let toast = notices.push(task_notice("import:fixture"));
        let feed = notices.page(None, false);
        assert!(!serde_json::to_string(&feed)
            .unwrap()
            .contains("import:fixture"));
        assert!(feed.fields[0].unread);
        assert_eq!(notices.unread(), 1);
        assert_eq!(feed.style, Style::Feed);
        assert_eq!(feed.fields[0].label, "任务完成");
        assert_eq!(feed.fields[0].detail, "存档 校验通过");
        assert_eq!(feed.fields[0].value, "任务通知");
        assert_eq!(feed.fields[0].timestamp.len(), 5);
        assert_eq!(feed.fields[1].footer.unwrap().nav, Nav::X);
        let reader = notices.page(Some(&toast.id), false);
        assert_eq!(reader.style, Style::Reader);
        assert_eq!(
            reader.note,
            format!("任务通知 · {}", feed.fields[0].timestamp)
        );
        assert_eq!(reader.body, "存档\n校验通过");
        assert_eq!(reader.fields.len(), 1);
        assert_eq!(reader.fields[0].key, "notices.close");
        assert_eq!(notices.unread(), 0);
        let list = notices.page(None, false);
        assert_eq!(list.fields.len(), 1);
        assert!(!list.fields[0].unread);
    }

    #[test]
    fn a_retired_import_does_not_retarget_old_notifications() {
        let mut n = isolated();
        let draft = "import:fixture";
        let first = n.push_workflow(task_notice(draft)).unwrap();
        assert!(n.retire_task(draft));
        assert!(!n.retire_task(draft));
        let second = n.push_workflow(task_notice(draft)).unwrap();
        assert_ne!(first.id, second.id);
        assert!(n.task(&first.id).is_none());
        assert!(n.action(Some(&first.id), "notices.task").is_err());
        assert_eq!(n.task(&second.id).as_deref(), Some(draft));
    }

    #[test]
    fn workflow_status_reuses_the_open_reader_and_silences_duplicates() {
        let mut notices = isolated();
        let initial = task_notice("import:fixture");
        let first = notices.push_workflow(initial.clone()).unwrap();
        notices.page(Some(&first.id), true);
        assert!(notices.push_workflow(initial.clone()).is_none());
        let waiting = notices
            .push_workflow(Toast {
                body: "等待密码".into(),
                ..initial
            })
            .unwrap();
        assert_eq!(waiting.id, first.id);
        assert!(!notices.exists(&first.id, first.generation));
        assert_eq!(notices.task(&waiting.id).as_deref(), Some("import:fixture"));
        assert_eq!(notices.page(Some(&first.id), true).body, "等待密码");
        assert_eq!(notices.page(None, true).fields.len(), 1);
    }

    #[test]
    fn a_new_import_failure_attempt_reuses_history_and_refreshes_the_banner() {
        let mut notices = isolated();
        let task = "import:fixture";
        let first = Toast {
            title: "导入未完成".into(),
            body: "来源或游戏库暂时不可用".into(),
            generation: 11,
            ..task_notice(task)
        };
        let popup = notices.push_import_failure(first.clone()).unwrap();
        assert_eq!(notices.task(&popup.id).as_deref(), Some(task));
        assert!(notices.push_import_failure(first.clone()).is_none());
        notices.page(Some(&popup.id), true);
        assert_eq!(notices.unread(), 0);
        let retry = notices
            .push_import_failure(Toast {
                generation: 19,
                ..first.clone()
            })
            .unwrap();
        assert_eq!(retry.id, popup.id);
        assert!(!notices.active(&popup.id, popup.generation));
        assert!(notices.active(&retry.id, retry.generation));
        assert!(notices.push_import_failure(first).is_none());
        assert_eq!(notices.unread(), 1);
        assert_eq!(notices.history.len(), 1);
    }

    #[test]
    fn long_text_stays_in_one_reader_and_read_all_keeps_history() {
        let mut notices = isolated();
        let empty = notices.page(None, false);
        assert_eq!(empty.note, "暂无通知");
        assert!(empty.fields.is_empty());
        let long = "文\n".repeat(MAX_BODY_BYTES);
        let a = notices.push(Toast {
            body: long.clone(),
            ..task_notice("home")
        });
        notices.push(task_notice("files"));
        assert_eq!(notices.unread(), 2);
        assert_eq!(
            notices.action(None, "notices.read_all").unwrap(),
            Effect::List
        );
        assert_eq!(notices.unread(), 0);
        let feed = notices.page(None, false);
        assert_eq!(feed.fields.len(), 2);
        assert_eq!(feed.fields[1].key, format!("notices.open.{}", a.id));
        assert!(feed.fields[1].detail.chars().count() <= 53);
        let reader = notices.page(Some(&a.id), true);
        assert_eq!(reader.body, long[..MAX_BODY_BYTES].trim());
        assert_eq!(reader.fields.len(), 2);
        assert_eq!(reader.fields[0].label, "查看游戏库");
        assert!(serde_json::to_vec(&reader).unwrap().len() < MAX_BODY_BYTES * 2);
    }

    #[test]
    fn local_history_remains_usable_without_a_native_service() {
        let mut notices = isolated();
        assert!(matches!(
            notices.events().try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        ));
        notices.handle(Wire::Ready {
            instance: INSTANCE.into(),
            owned: false,
        });
        assert!(!notices.owned());
        assert!(notices.handle(wire(1, "Unmanaged")).is_none());
        let a = notices.push(task_notice("import:game"));
        let b = notices.push(task_notice("import:game"));
        assert_ne!(a.id, b.id);
        assert_ne!(a.generation, b.generation);
        assert_eq!(notices.task(&a.id).as_deref(), Some("import:game"));
        assert_eq!(notices.unread(), 2);
        assert_eq!(
            notices
                .action(None, &format!("notices.open.{}", a.id))
                .unwrap(),
            Effect::Detail(a.id.clone())
        );
        let page = notices.page(Some(&a.id), true);
        assert_eq!(page.fields[0].key, "notices.task");
        assert_eq!(page.fields[0].label, "查看导入任务");
        assert_eq!(page.fields[1].footer.unwrap().nav, Nav::X);
        assert_eq!(page.body, "存档\n校验通过");
        assert_eq!(notices.unread(), 1);
        assert_eq!(
            notices.action(Some(&a.id), "notices.task").unwrap(),
            Effect::Task("import:game".into())
        );
        assert_eq!(
            notices.action(Some(&a.id), "notices.close").unwrap(),
            Effect::List
        );
        assert!(!notices.exists(&a.id, a.generation));
        assert!(notices.action(Some(&a.id), "notices.task").is_err());
        assert_eq!(notices.task(&b.id).as_deref(), Some("import:game"));
        assert_eq!(notices.unread(), 1);
    }

    #[test]
    fn historical_text_survives_replacement_expiry_and_capacity_pressure() {
        let mut notices = isolated();
        notices.live.store(true, Ordering::Release);
        notices.handle(Wire::Ready {
            instance: INSTANCE.into(),
            owned: true,
        });
        let a = notices.handle(wire(1, "Original\u{202e} title")).unwrap();
        notices.page(Some(&a.id), false);
        let b = notices.handle(wire(2, "New title")).unwrap();
        assert_eq!(notices.unread(), 1);
        assert!(!notices.active(&a.id, a.generation));
        assert!(notices.active(&b.id, b.generation));
        assert!(notices.handle(wire(1, "Stale")).is_none());
        notices.handle(Wire::Closed {
            instance: INSTANCE.into(),
            id: 99,
            generation: 1,
        });
        assert!(notices.active(&b.id, b.generation));
        notices.handle(Wire::Closed {
            instance: INSTANCE.into(),
            id: 99,
            generation: 2,
        });
        assert!(!notices.active(&b.id, b.generation));
        for _ in 0..HISTORY_LIMIT + 20 {
            notices.push(task_notice("test"));
        }
        assert_eq!(notices.history.len(), HISTORY_LIMIT);
        let page = notices.page(Some(&a.id), false);
        assert_eq!(page.title, "Original title");
        assert_eq!(page.body, "Line one\n第二行\nLast line");
        assert_eq!(page.fields.len(), 1);
        assert_eq!(page.fields[0].key, "notices.close");
        assert!(notices.action(Some(&a.id), "notices.action.0").is_err());
        assert!(notices.exists(&a.id, a.generation));
        assert_eq!(
            notices.action(Some(&a.id), "notices.close").unwrap(),
            Effect::List
        );
        assert!(!notices.contains(&a.id));
    }

    #[test]
    fn expired_native_actions_are_unavailable_before_a_close_event() {
        let mut notices = isolated();
        notices.live.store(true, Ordering::Release);
        notices.handle(Wire::Ready {
            instance: INSTANCE.into(),
            owned: true,
        });
        let mut message = wire(1, "Timeout");
        if let Wire::Notify { timeout_ms, .. } = &mut message {
            *timeout_ms = Some(0);
        }
        assert!(notices.handle(message).is_none());
        let id = notices.history[0].toast.id.clone();
        let reader = notices.page(Some(&id), false);
        assert_eq!(reader.fields.len(), 1);
        assert_eq!(reader.fields[0].key, "notices.close");
        assert!(notices.action(Some(&id), "notices.action.0").is_err());
        assert_eq!(
            notices.action(Some(&id), "notices.close").unwrap(),
            Effect::List
        );
        assert!(!notices.contains(&id));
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
        let id = toast.id.as_str();
        assert!(notices
            .action(Some(id), "notices.action.internal-key")
            .is_err());
        assert!(notices.action(Some(id), "notices.action.9").is_err());
        assert_eq!(
            notices.action(Some(id), "notices.action.0").unwrap(),
            Effect::Detail(id.into())
        );
        assert!(notices.action(Some(id), "notices.action.0").is_err());
        let result = notices
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(result, Wire::Result { ok: true, .. }));
        assert!(notices.action_succeeded(id, &result));
        assert!(!notices.action_succeeded("other", &result));
        notices.handle(result.clone());
        assert!(!notices.action_succeeded(id, &result));
        assert!(notices.contains(id));
        let next = |notices: &mut Notices| {
            let event = notices
                .events()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            notices.handle(event);
        };
        notices.action(Some(id), "notices.close").unwrap();
        assert!(notices.action(Some(id), "notices.close").is_err());
        assert!(notices
            .page(Some(id), false)
            .fields
            .iter()
            .all(|field| field.disabled));
        next(&mut notices);
        assert!(notices.contains(id));
        assert!(!notices.page(Some(id), false).error.is_empty());
        notices.action(Some(id), "notices.close").unwrap();
        next(&mut notices);
        assert!(notices.contains(id));
        assert!(notices.action(Some(id), "notices.close").is_err());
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
        notices.action(Some(&toast.id), "notices.action.0").unwrap();
        assert!(requester.wait().unwrap().success());
        notices.shutdown();
        assert!(Command::new("/usr/bin/python3").args(["-I", "-B", "-c",
            "import dbus,sys;sys.exit(int(dbus.SessionBus().name_has_owner('org.freedesktop.Notifications')))"])
            .status().unwrap().success());
        println!("wdeck-bus-roundtrip-ok");
    }
}
