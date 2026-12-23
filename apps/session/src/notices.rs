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
use wdeck_protocol::{Field, Page, Style, Toast};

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

struct NativeNotice {
    instance: String,
    id: u32,
    generation: u64,
    app: String,
    actions: Vec<SourceAction>,
    deadline: Option<Instant>,
    pending: Option<u64>,
    error: Option<&'static str>,
}

impl NativeNotice {
    fn active(&self) -> bool {
        self.deadline
            .is_none_or(|deadline| Instant::now() < deadline)
    }
}

enum Source {
    Task(Option<String>),
    System(NativeNotice),
}

struct Notice {
    toast: Toast,
    source: Source,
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
                instance, id, generation, app_name, summary, body, timeout_ms, actions,
            } => {
                if self.instance.as_deref() != Some(&instance) || id == 0
                    || generation <= self.last_native_generation
                {
                    return None;
                }
                self.last_native_generation = generation;
                for notice in &mut self.history {
                    if matches!(&notice.source, Source::System(native) if native.instance == instance && native.id == id) {
                        notice.closed = true;
                        notice.read = true;
                    }
                }
                let app = bounded_text(&app_name, 128, false);
                let title = title_or_fallback(&summary, if app.is_empty() { "系统通知" } else { &app });
                let body = bounded_text(&body, MAX_BODY_BYTES, true);
                let mut keys = HashSet::new();
                let actions = actions.into_iter().take(MAX_ACTIONS).filter_map(|action| {
                    let label = bounded_text(&action.label, 160, false);
                    if label.is_empty() || action.key.is_empty() || action.key.len() > 128
                        || action.key.chars().any(hidden) || !keys.insert(action.key.clone())
                    {
                        return None;
                    }
                    Some(SourceAction { key: action.key, label })
                }).collect();
                let deadline = timeout_ms.map(|timeout| Instant::now()
                    + Duration::from_millis(u64::from(timeout.min(60_000))));
                let pop = self.owned() && deadline.is_none_or(|deadline| Instant::now() < deadline);
                let native = NativeNotice {
                    instance, id, generation, app, actions, deadline, pending: None, error: None,
                };
                let toast = self.store(title, body, Source::System(native));
                return pop.then_some(toast);
            }
            Wire::Closed { instance, id, generation } => {
                if let Some(notice) = self.history.iter_mut().find(|notice| {
                    matches!(&notice.source, Source::System(native) if native.instance == instance
                        && native.id == id && native.generation == generation)
                }) {
                    notice.closed = true;
                }
            }
            Wire::Result { request: Some(request), ok, reason } => {
                if let Some(notice) = self.history.iter_mut().find(|notice| {
                    matches!(&notice.source, Source::System(native) if native.pending == Some(request))
                }) {
                    if let Source::System(native) = &mut notice.source {
                        native.pending = None;
                        if ok {
                            native.error = None;
                        } else if matches!(reason.as_deref(), Some("stale_notification" | "source_disconnected")) {
                            notice.closed = true;
                            native.error = Some("来源已关闭此通知");
                        } else {
                            native.error = Some("来源暂时无法处理此操作");
                        }
                    }
                }
            }
            Wire::Result { request: None, .. } => {}
            Wire::Stopped | Wire::Unavailable => self.disconnect(),
        }
        None
    }

    /// An internal toast uses its input ID only as the task backlink.
    pub fn push(&mut self, toast: Toast) -> Toast {
        let task =
            (!toast.id.is_empty() && toast.id.len() <= 4096 && !toast.id.chars().any(hidden))
                .then_some(toast.id);
        let title = title_or_fallback(&toast.title, "任务通知");
        let body = bounded_text(&toast.body, MAX_BODY_BYTES, true);
        self.store(title, body, Source::Task(task))
    }

    pub fn task(&self, id: &str) -> Option<String> {
        self.get(id).and_then(|notice| match &notice.source {
            Source::Task(task) => task.clone(),
            Source::System(_) => None,
        })
    }

    /// Captured IDs remain valid for historical detail after the native notice closes.
    pub fn exists(&self, id: &str, generation: u64) -> bool {
        self.get(id)
            .is_some_and(|notice| notice.toast.generation == generation)
    }

    pub fn active(&self, id: &str, generation: u64) -> bool {
        self.get(id).is_some_and(|notice| {
            notice.toast.generation == generation
                && !notice.closed
                && match &notice.source {
                    Source::Task(_) => true,
                    Source::System(native) => self.owned() && native.active(),
                }
        })
    }

    pub fn unread(&self) -> usize {
        self.history.iter().filter(|notice| !notice.read).count()
    }

    pub fn page(&mut self, detail: Option<&str>, private: bool) -> Page {
        self.pinned = detail
            .filter(|id| self.get(id).is_some())
            .map(str::to_owned);
        if let Some(id) = detail {
            if let Some(notice) = self.history.iter_mut().find(|notice| notice.toast.id == id) {
                notice.read = true;
            }
            return self.detail_page(id);
        }
        let mut page = Page::new("notices", "通知");
        if !self.owned() {
            page.note = "系统通知服务未接入。任务通知仍可查看。".into();
        }
        if self.history.is_empty() {
            page.push(Field::new("notices.empty", "暂无通知").readonly());
            return page;
        }
        if self.unread() > 0 {
            page.push(Field::new("notices.read_all", "全部标为已读").action());
        }
        for notice in self.history.iter().rev() {
            let source = notice.source_label();
            let summary = if private {
                String::new()
            } else {
                concise_text(&notice.toast.body, 52)
            };
            let detail = if private {
                "打开查看内容".into()
            } else if summary.is_empty() {
                source.to_owned()
            } else {
                format!("{source} · {summary}")
            };
            let mut field = Field::new(
                format!("notices.open.{}", notice.toast.id),
                if private { source } else { &notice.toast.title },
            )
            .note(detail)
            .action();
            if !notice.read {
                field.value = "未读".into();
            }
            page.push(field);
        }
        page
    }

    pub fn action(&mut self, detail: Option<&str>, key: &str) -> Result<Effect> {
        if key == "notices.list" {
            self.pinned = None;
            return Ok(Effect::List);
        }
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
        let notice = self
            .get(id)
            .ok_or_else(|| anyhow!("这条通知已不在历史中"))?;
        if key == "notices.task" {
            return Ok(Effect::Task(
                self.task(id).ok_or_else(|| anyhow!("通知没有关联任务"))?,
            ));
        }
        if key == "notices.close" && matches!(&notice.source, Source::Task(_)) {
            let notice = self
                .history
                .iter_mut()
                .find(|notice| notice.toast.id == id)
                .ok_or_else(|| anyhow!("这条通知已不在历史中"))?;
            notice.closed = true;
            notice.read = true;
            return Ok(Effect::Detail(id.to_owned()));
        }
        let Source::System(native) = &notice.source else {
            bail!("通知操作不可用")
        };
        ensure!(
            !notice.closed && self.owned() && native.active(),
            "来源已关闭此通知"
        );
        ensure!(native.pending.is_none(), "正在等待通知来源处理");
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
        if let Some(Notice {
            source: Source::System(native),
            read,
            ..
        }) = self.history.iter_mut().find(|notice| notice.toast.id == id)
        {
            native.pending = Some(request);
            native.error = None;
            *read = true;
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

    fn detail_page(&self, id: &str) -> Page {
        let Some(notice) = self.get(id) else {
            return Page::new("notices.detail", "通知详情")
                .style(Style::Detail)
                .note("这条通知已不在历史中。")
                .fields([Field::new("notices.list", "返回通知列表").action()]);
        };
        let mut page = Page::new(format!("notices.detail.{id}"), &notice.toast.title)
            .style(Style::Detail)
            .note(notice.source_label());
        for (index, text) in body_rows(&notice.toast.body).into_iter().enumerate() {
            page.push(Field::new(format!("notices.body.{index}"), text).readonly());
        }
        match &notice.source {
            Source::Task(task) => {
                if task.is_some() {
                    page.cursor = "notices.task".into();
                    page.push(Field::new("notices.task", "打开任务").action().primary());
                }
                if !notice.closed {
                    page.push(Field::new("notices.close", "关闭通知").action());
                }
            }
            Source::System(native) => {
                let enabled =
                    !notice.closed && self.owned() && native.active() && native.pending.is_none();
                if let Some(error) = native.error {
                    page.error = error.to_owned();
                }
                for (index, action) in native.actions.iter().enumerate() {
                    page.push(
                        Field::new(format!("notices.action.{index}"), &action.label)
                            .action()
                            .off(!enabled),
                    );
                }
                if !notice.closed && native.active() && self.owned() {
                    page.push(
                        Field::new("notices.close", "关闭通知")
                            .action()
                            .off(!enabled),
                    );
                }
            }
        }
        page.push(Field::new("notices.list", "返回通知列表").action());
        page
    }
}

impl Notice {
    fn source_label(&self) -> &str {
        match &self.source {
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

fn body_rows(body: &str) -> Vec<String> {
    const COLUMNS: usize = 44;
    if body.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for paragraph in body.split('\n') {
        let mut line = String::new();
        let mut columns = 0;
        for ch in paragraph.chars() {
            let width = if ch == '\t' {
                4
            } else if ch.is_ascii() {
                1
            } else {
                2
            };
            if columns + width > COLUMNS {
                lines.push(std::mem::take(&mut line));
                columns = 0;
            }
            if ch == '\t' {
                line.push_str("    ");
            } else {
                line.push(ch);
            }
            columns += width;
        }
        lines.push(line);
    }
    lines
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
    fn privacy_hides_title_and_preview_until_explicit_open() {
        let mut notices = isolated();
        let toast = notices.push(task_notice("import:private"));
        let list = notices.page(None, true);
        let wire = serde_json::to_string(&list).unwrap();
        assert!(!wire.contains("任务完成") && !wire.contains("校验通过"));
        assert!(wire.contains("任务通知") && wire.contains("未读"));
        assert_eq!(notices.unread(), 1);
        assert!(serde_json::to_string(&notices.page(None, false))
            .unwrap()
            .contains("校验通过"));
        assert!(serde_json::to_string(&notices.page(Some(&toast.id), true))
            .unwrap()
            .contains("校验通过"));
        assert_eq!(notices.unread(), 0);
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
        assert_eq!(page.cursor, "notices.task");
        assert!(page.fields.iter().any(|field| field.label == "校验通过"));
        assert_eq!(notices.unread(), 1);
        assert_eq!(
            notices.action(Some(&a.id), "notices.close").unwrap(),
            Effect::Detail(a.id.clone())
        );
        assert!(!notices.active(&a.id, a.generation));
        assert!(notices.exists(&a.id, a.generation));
        assert_eq!(
            notices.action(Some(&a.id), "notices.task").unwrap(),
            Effect::Task("import:game".into())
        );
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
        notices.page(Some(&a.id), true);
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
        let page = notices.page(Some(&a.id), true);
        assert_eq!(page.title, "Original title");
        assert!(page.fields.iter().any(|field| field.label == "第二行"));
        assert!(notices.action(Some(&a.id), "notices.action.0").is_err());
        assert!(notices.exists(&a.id, a.generation));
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
for line in sys.stdin:
    message = json.loads(line)
    with open({path}, "a", encoding="utf8") as log:
        print(line.strip(), file=log)
    if message["command"] == "shutdown":
        print(json.dumps(dict(event="stopped")), flush=True)
        break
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
        notices.handle(result);
        notices.shutdown();
        assert!(!notices.owned());
        let commands = fs::read_to_string(command_log).unwrap();
        let commands = commands
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["instance"], INSTANCE);
        assert_eq!(commands[0]["id"], 41);
        assert_eq!(commands[0]["generation"], 8);
        assert_eq!(commands[0]["key"], "internal-key");
        assert_eq!(commands[1]["command"], "shutdown");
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
