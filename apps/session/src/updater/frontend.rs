//! Signed release selection is separate from the vendor system updater.
//! All I/O runs off the event loop. Only this session can approve the last step.
use super::{identity, route, NetworkRoute, Progress, Request, Schedule, Scope, FRONTEND};
use crate::{db, scene::PowerSeat, update_guard, Paths};
use crossbeam_channel::{bounded, Receiver, Sender};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{fs::MetadataExt, process::CommandExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

const ERROR: &str = "未能核对版本，请检查安装文件";
const CANDIDATE_CHANGED: &str = "发布版本已变化，正在重新检查";
const CHANGED: &str = "版本或来源已变化，请重新检查";
const CANCELLED: &str = "操作已取消，启动版本未更改";
const SEAT_CHANGED: &str = "当前会话已变化，启动版本未更改";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Inspect,
    Activate,
    Check,
    Install,
    Continue,
    Discard,
    Rollback,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Proposal {
    pub action: Action,
    pub proof: String,
    pub target: String,
    pub bytes: Option<u64>,
    pub withdraw: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SystemState {
    Verified,
    Unknown,
    Blocked,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SourceKind {
    Github,
    Https,
    Local,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum UpdatePhase {
    Discarding,
    Prepared,
    SystemRequired,
}

#[derive(Clone, Copy, Debug, Deserialize)]
enum SystemReason {
    #[serde(rename = "system-required")]
    Required,
    #[serde(rename = "system-unavailable")]
    Unavailable,
    #[serde(rename = "system-incompatible")]
    Incompatible,
    #[serde(rename = "system-recovery")]
    Recovery,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ServiceAdvice {
    Setup,
    Repair,
    Update,
    Review,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Maintenance {
    #[serde(rename = "armada-update")]
    pub armada_update: Option<ServiceAdvice>,
    pub power: Option<ServiceAdvice>,
    pub desktop_kit: bool,
}

impl Maintenance {
    pub fn setup(&self) -> bool {
        [self.armada_update, self.power].contains(&Some(ServiceAdvice::Setup))
    }
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Status {
    pub maintenance: Option<Maintenance>,
    pub selected: String,
    pub selected_serial: Option<u64>,
    pub candidate_serial: Option<u64>,
    pub source_kind: Option<SourceKind>,
    pub relogin_required: Option<bool>,
    pub active: Option<String>,
    pub notes: Option<String>,
    pub channel: String,
    pub previous: Option<String>,
    rollback: Option<String>,
    pub candidate: Option<String>,
    install: Option<String>,
    pub size: Option<u64>,
    pub prepared: Option<String>,
    prepared_size: Option<u64>,
    update_phase: Option<UpdatePhase>,
    reason: Option<SystemReason>,
    #[serde(rename = "continue")]
    resume: Option<String>,
    discard: Option<String>,
    discarded: Option<String>,
    pub system_state: Option<SystemState>,
}

fn valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 80
        && tag.as_bytes()[0].is_ascii_alphanumeric()
        && tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

impl Status {
    // Inspect reports local facts only. Keep the last signed offer solely
    // for the same installation. Install rechecks its proof at the source.
    fn retain_offer(&mut self, old: &Self) -> bool {
        if self.selected == old.selected
            && self.active == old.active
            && self.selected_serial == old.selected_serial
            && self.channel == old.channel
            && self.source_kind == old.source_kind
            && self.previous == old.previous
            && self.rollback == old.rollback
            && self.prepared.is_none()
            && self.candidate.is_none()
        {
            self.candidate.clone_from(&old.candidate);
            self.candidate_serial = old.candidate_serial;
            self.install.clone_from(&old.install);
            self.notes.clone_from(&old.notes);
            self.size = old.size;
            return true;
        }
        false
    }

    fn forget_offer(&mut self) {
        self.candidate = None;
        self.candidate_serial = None;
        self.install = None;
        self.notes = None;
        self.size = None;
    }

    pub fn needs_system(&self) -> bool {
        matches!(self.update_phase, Some(UpdatePhase::SystemRequired))
    }

    pub fn preparation_note(&self) -> Option<&'static str> {
        if matches!(self.update_phase, Some(UpdatePhase::Discarding)) {
            return Some("上次清理未完成，请再次确认放弃更新");
        }
        if matches!(self.update_phase, Some(UpdatePhase::Prepared)) {
            return Some("更新已下载，可以继续安装");
        }
        Some(match self.reason? {
            SystemReason::Required => "更新已下载，需要先更新系统组件",
            SystemReason::Unavailable => "暂时无法核对系统组件，请稍后继续更新",
            SystemReason::Incompatible => "已安装的系统组件与此版本不兼容",
            SystemReason::Recovery => "需要先完成系统组件恢复",
        })
    }

    fn matches_response(
        &self,
        request: &Action,
        proposal: Option<&Proposal>,
        committed: bool,
        running: &str,
    ) -> bool {
        let Some(proposal) = proposal else {
            return self.discarded.is_none()
                && !matches!(
                    request,
                    Action::Install | Action::Continue | Action::Discard | Action::Rollback
                );
        };
        if &proposal.action != request {
            return false;
        }
        if let Some(prepared) = &self.prepared {
            return matches!(request, Action::Install | Action::Continue)
                && !committed
                && self.selected == running
                && self.active.as_deref() == Some(running)
                && prepared == &proposal.target
                && matches!(self.update_phase, Some(UpdatePhase::SystemRequired))
                && self.prepared_size == proposal.bytes;
        }
        if !committed {
            return false;
        }
        match request {
            Action::Discard => {
                self.selected == running
                    && self.active.as_deref() == Some(running)
                    && self.discarded.as_ref() == Some(&proposal.target)
            }
            Action::Install | Action::Continue | Action::Rollback => {
                self.discarded.is_none() && self.selected == proposal.target
            }
            _ => false,
        }
    }

    fn checked(self) -> Result<Self> {
        let proof = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let waiting = self.prepared.is_some();
        let valid_phase = match self.update_phase {
            None | Some(UpdatePhase::Discarding) => self.reason.is_none(),
            Some(UpdatePhase::Prepared) => {
                self.reason.is_none() && self.system_state == Some(SystemState::Verified)
            }
            Some(UpdatePhase::SystemRequired) => {
                self.reason.is_some()
                    && matches!(
                        self.system_state,
                        Some(SystemState::Blocked | SystemState::Unknown)
                    )
            }
        };
        if !valid_phase
            || [self.selected_serial, self.candidate_serial]
                .into_iter()
                .flatten()
                .any(|n| n == 0 || n > i64::MAX as u64)
            || (self.candidate_serial.is_some() && self.candidate.is_none())
            || waiting != self.update_phase.is_some()
            || (waiting && !matches!(self.update_phase, Some(UpdatePhase::Discarding)))
                != self.resume.is_some()
            || self.resume.is_some() != self.prepared_size.is_some()
            || self
                .prepared_size
                .is_some_and(|n| n == 0 || n > 256 * 1024 * 1024)
            || waiting != self.discard.is_some()
            || (waiting
                && (self.active.as_ref() != Some(&self.selected)
                    || self.prepared.as_ref() == Some(&self.selected)
                    || self.prepared == self.previous
                    || self.candidate.is_some()
                    || self.discarded.is_some()
                    || self.resume == self.discard))
            || self.active.as_ref().is_some_and(|s| !valid_tag(s))
            || self
                .notes
                .as_ref()
                .is_some_and(|s| s.len() > 2048 || s.chars().any(|c| c.is_control() && c != '\n'))
            || !valid_tag(&self.selected)
            || !valid_tag(&self.channel)
            || self
                .previous
                .iter()
                .chain(self.candidate.iter())
                .chain(self.prepared.iter())
                .chain(self.discarded.iter())
                .any(|s| !valid_tag(s))
            || self
                .rollback
                .iter()
                .chain(self.install.iter())
                .chain(self.resume.iter())
                .chain(self.discard.iter())
                .any(|s| !proof(s))
            || self.previous.is_some() != self.rollback.is_some()
            || self.candidate.is_some() != self.install.is_some()
            || self.candidate.is_some() != self.size.is_some()
            || self
                .size
                .is_some_and(|bytes| bytes == 0 || bytes > 256 * 1024 * 1024)
        {
            return Err(ERROR);
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Message {
    Route,
    Progress {
        bytes: u64,
    },
    VerifyProgress {
        bytes: u64,
        total: u64,
    },
    Verifying,
    Phase {
        phase: Phase,
    },
    Ready {
        proof: String,
    },
    Status(Box<Status>),
    Error {
        code: String,
        retry_after: Option<u64>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Checking,
    Extracting,
    Committing,
    Retrying,
}

fn reason(code: &str) -> &'static str {
    match code {
        "materials-conflict" => "已有待处理的更新，请先继续或放弃",
        "system-required" => "请先完成系统组件更新",
        "system-unavailable" => "暂时无法核对系统组件",
        "system-incompatible" => "当前系统组件与目标版本不兼容",
        "system-recovery" => "请先恢复系统组件",
        "unconfigured" => "未配置可信发布源，请先由发行方绑定公钥和频道",
        "unmanaged" => "请从正式安装的 wDeck 中检查更新",
        "state" => "本机更新记录与安装不一致，请重新核对可信版本",
        "rate-limit" => "发布服务暂时限制访问，请稍后再试",
        "source" => "无法读取更新源，请检查网络、代理或发布目录",
        "signature" => "发布签名无效，已停止更新",
        "incompatible" => "版本、架构或游戏库不兼容，请使用独立安装器",
        "expired" => "发布清单已过期或时间异常，请核对系统时间",
        "checksum" | "size" => "安装包不完整或校验失败，请重新检查",
        "older" => "发布序号早于本机记录，或同一序号内容已变化",
        "busy" => "另一个安装任务正在运行，请稍后重试",
        "scratch" => "更新暂存目录已变化，请检查后再试",
        "space" => "本机存储空间不足，请先清理空间",
        "cancelled" => CANCELLED,
        "conflict" => "同名版本已存在，无法安全替换",
        "changed" => CHANGED,
        "candidate-changed" => CANDIDATE_CHANGED,
        _ => ERROR,
    }
}

// The only rate-limited source is the stable GitHub release feed. A job
// runs alone and terminates on a limit, so a bounded snapshot suffices.
#[derive(Clone, Default)]
struct Backoffs(Vec<(String, Instant)>);

struct Attempt {
    key: String,
    epoch: u64,
}

impl Backoffs {
    const MAX: usize = 16;

    fn admit(&self, route: &NetworkRoute, epoch: u64, now: Instant) -> Result<Attempt> {
        let key = identity(FRONTEND, route);
        if self.0.iter().any(|(k, until)| *k == key && *until > now) {
            return Err(reason("rate-limit"));
        }
        Ok(Attempt { key, epoch })
    }

    fn record(&mut self, key: String, until: Instant, now: Instant) {
        self.0.retain(|(_, deadline)| *deadline > now);
        if until <= now {
            return;
        }
        if let Some((_, old)) = self.0.iter_mut().find(|(k, _)| *k == key) {
            *old = (*old).max(until);
            return;
        }
        if self.0.len() == Self::MAX {
            let (first, _) = self
                .0
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.1)
                .unwrap();
            self.0.swap_remove(first);
        }
        self.0.push((key, until));
    }
}

enum Reply {
    Progress(&'static str, u64),
    Stage(&'static str),
    Backoff(Attempt, Instant),
    Ready(Sender<bool>),
    Complete(Box<Outcome>),
}
struct Outcome {
    result: Result<Status>,
    local: Option<Status>,
}
impl Reply {
    fn complete(result: Result<Status>, local: Option<Status>) -> Self {
        Self::Complete(Box::new(Outcome { result, local }))
    }
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            // The child is the leader of a dedicated process group.
            let group = -(self.0.id() as i32);
            unsafe {
                libc::kill(group, libc::SIGTERM);
            }
            let end = Instant::now() + Duration::from_millis(900);
            while Instant::now() < end {
                if self.0.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            unsafe {
                libc::kill(group, libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
}

#[derive(Clone)]
struct Installation {
    root: PathBuf,
    home: PathBuf,
    data: PathBuf,
    library: [u64; 2],
}

impl Installation {
    fn identify(paths: &Paths) -> Option<Self> {
        let root = paths.bin.parent()?;
        if root.parent()? != paths.home.join(".local/share/wdeck/releases")
            || !valid_tag(root.file_name()?.to_str()?)
        {
            return None;
        }
        let meta = paths.data.join("library.sqlite").symlink_metadata().ok()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return None;
        }
        Some(Self {
            root: root.to_owned(),
            home: paths.home.clone(),
            data: paths.data.parent()?.to_owned(),
            library: [meta.dev(), meta.ino()],
        })
    }

    fn command(&self) -> Command {
        let mut c = Command::new("/usr/bin/python3");
        c.args(["-I", "-B"])
            .arg(self.root.join("platform/armada/wdeck-update.py"))
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.data)
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C.UTF-8")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let parent = std::process::id();
        // No filesystem or allocator calls in the forked child.
        unsafe {
            c.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        c
    }
}

struct Job {
    backoffs: Backoffs,
    network_epoch: Arc<AtomicU64>,
    install: Installation,
    request: Action,
    proposal: Option<(Proposal, PowerSeat)>,
    cancel: Arc<AtomicBool>,
    tx: Sender<Reply>,
    require_selected: bool,
}
impl Job {
    fn stop(&self, start: Instant, committed: bool) -> Result<()> {
        let deadline = if self.proposal.is_some() { 1350 } else { 48 };
        if start.elapsed() >= Duration::from_secs(deadline) {
            return Err("操作超时，请稍后重试");
        }
        if !committed && self.cancel.load(Ordering::Acquire) {
            return Err(CANCELLED);
        }
        Ok(())
    }

    fn ready(&self, proof: &str, start: Instant) -> Result<()> {
        // Vendor checks may perform I/O. Only signal the UI thread for the
        // short-lived grant after they have completed.
        let seat = if self.request == Action::Activate {
            if self.install.root.file_name().and_then(|tag| tag.to_str()) != Some(proof) {
                return Err(CHANGED);
            }
            None
        } else {
            let Some((_, seat)) = self.proposal.as_ref().filter(|(p, _)| p.proof == proof) else {
                return Err(CHANGED);
            };
            update_guard::check().map_err(|_| "请先确认系统更新已结束")?;
            Some(seat)
        };
        if cfg!(target_arch = "aarch64")
            && crate::enabled("WDECK_MANAGED")
            && !std::env::var("WDECK_SESSION_ID")
                .ok()
                .and_then(|id| wdeck_device::Device::for_session(id).ok())
                .is_some_and(|device| device.active())
        {
            return Err(SEAT_CHANGED);
        }
        let (give, take) = bounded(1);
        self.tx
            .send_timeout(Reply::Ready(give), Duration::from_millis(500))
            .map_err(|_| CANCELLED)?;
        let granted = take.recv_timeout(Duration::from_secs(2)).unwrap_or(false);
        self.stop(start, false)?;
        // Check the original seat. Dropping and reacquiring the seat while
        // downloading must not authorize an old installation request.
        if seat.is_some_and(|s| !s.still_active()) {
            return Err(SEAT_CHANGED);
        }
        if !granted {
            return Err("系统状态已变化，启动版本未更改");
        }
        Ok(())
    }

    fn perform(&self) {
        let result = self.run();
        // Failure can follow an accepted manifest, staging or an interrupted
        // link switch. Always obtain a fresh local decision, even offline.
        let local = if result.is_err() && self.request != Action::Inspect {
            Self {
                request: Action::Inspect,
                backoffs: Backoffs::default(),
                network_epoch: self.network_epoch.clone(),
                require_selected: false,
                install: self.install.clone(),
                proposal: None,
                tx: self.tx.clone(),
                cancel: Arc::new(AtomicBool::new(false)),
            }
            .run()
            .ok()
        } else {
            None
        };
        let _ = self.tx.send(Reply::complete(result, local));
    }

    fn run(&self) -> Result<Status> {
        let start = Instant::now();
        let mut cmd = self.install.command();
        if matches!(self.request, Action::Check | Action::Install) {
            cmd.env("WDECK_UPDATE_ROUTE_PIPE", "1");
        }
        if self.request == Action::Activate
            && self.require_selected
            && crate::enabled("WDECK_MANAGED")
        {
            let id = std::env::var("WDECK_SESSION_ID").map_err(|_| SEAT_CHANGED)?;
            if !wdeck_device::Device::for_session(id).is_ok_and(|device| device.active()) {
                return Err(SEAT_CHANGED);
            }
        }
        if self.proposal.is_some() {
            update_guard::check().map_err(|_| "请先确认系统更新已结束")?;
        }
        self.stop(start, false)?;
        let mut child = Process(cmd.spawn().map_err(|_| ERROR)?);
        let mut input = child.0.stdin.take().ok_or(ERROR)?;
        let mut output = child.0.stdout.take().ok_or(ERROR)?;
        let mut query = serde_json::json!({"op":self.request,"library":self.install.library,"proof":self.proposal.as_ref().map(|(p, _)| &p.proof)});
        if self.require_selected {
            query["require_selected"] = true.into();
        }
        writeln!(input, "{query}").map_err(|_| ERROR)?;
        let mut buffer = [0; 2048];
        let mut line = Vec::with_capacity(256);
        let mut committed = false;
        let mut attempt = None;
        let mut last = None;
        let mut count = 0;
        loop {
            self.stop(start, committed)?;
            let mut descriptor = libc::pollfd {
                fd: output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut descriptor, 1, 100) };
            if ready == 0
                || ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {
                continue;
            }
            if ready < 0 {
                return Err(ERROR);
            }
            let size = output.read(&mut buffer).map_err(|_| ERROR)?;
            if size == 0 {
                break;
            }
            for &byte in &buffer[..size] {
                if line.len() > 2048 || last.is_some() {
                    return Err(ERROR);
                }
                if byte != b'\n' {
                    line.push(byte);
                    continue;
                }
                count += 1;
                if count > 6000 || last.is_some() {
                    return Err(ERROR);
                }
                let message: Message = serde_json::from_slice(&line).map_err(|_| ERROR)?;
                line.clear();
                match message {
                    Message::Route
                        if !committed
                            && matches!(self.request, Action::Check | Action::Install) =>
                    {
                        let epoch = self.network_epoch.load(Ordering::Acquire);
                        let current = route(Scope::Wdeck)
                            .map_err(|_| "无法确认网络或代理，请在网络代理中重新选择")?;
                        self.stop(start, false)?;
                        attempt = Some(self.backoffs.admit(&current, epoch, Instant::now())?);
                        let reply = serde_json::json!({"https_proxy":current.endpoint().map_or("",|p|p.url()),"no_proxy":current.no_proxy()});
                        writeln!(input, "{reply}").map_err(|_| ERROR)?;
                    }
                    Message::Progress { bytes }
                        if self.request == Action::Install
                            && !committed
                            && self
                                .proposal
                                .as_ref()
                                .and_then(|(p, _)| p.bytes)
                                .is_some_and(|n| bytes <= n) =>
                    {
                        let _ = self.tx.try_send(Reply::Progress("正在下载", bytes));
                    }
                    Message::VerifyProgress { bytes, total }
                        if !committed
                            && bytes <= total
                            && self.proposal.as_ref().and_then(|(p, _)| p.bytes) == Some(total) =>
                    {
                        let _ = self.tx.try_send(Reply::Progress("正在校验安装包", bytes));
                    }
                    Message::Verifying if !committed => {
                        self.tx
                            .send(Reply::Stage("正在校验安装包"))
                            .map_err(|_| CANCELLED)?;
                    }
                    Message::Phase { phase } if !committed => {
                        let label = match phase {
                            Phase::Checking => "正在核对版本文件",
                            Phase::Extracting => "正在解包",
                            Phase::Committing => "正在提交启动版本",
                            Phase::Retrying => "网络中断，正在重试",
                        };
                        self.tx.send(Reply::Stage(label)).map_err(|_| CANCELLED)?;
                    }
                    Message::Ready { proof } if !committed => {
                        self.ready(&proof, start)?;
                        writeln!(input, "{}", serde_json::json!({"commit":proof}))
                            .map_err(|_| ERROR)?;
                        committed = true;
                    }
                    Message::Status(status) => {
                        let status = status.checked()?;
                        let running = self
                            .install
                            .root
                            .file_name()
                            .and_then(|tag| tag.to_str())
                            .ok_or(ERROR)?;
                        if !status.matches_response(
                            &self.request,
                            self.proposal.as_ref().map(|(p, _)| p),
                            committed,
                            running,
                        ) {
                            return Err(CHANGED);
                        }
                        last = Some(status)
                    }
                    Message::Error { code, retry_after } => {
                        if code == "rate-limit" {
                            let until = Instant::now()
                                + Duration::from_secs(retry_after.unwrap_or(60).clamp(1, 86400));
                            self.tx
                                .send(Reply::Backoff(attempt.take().ok_or(ERROR)?, until))
                                .map_err(|_| CANCELLED)?;
                        }
                        return Err(reason(&code));
                    }
                    _ => return Err(ERROR),
                }
            }
        }
        if !line.is_empty() {
            return Err(ERROR);
        }
        while child.0.try_wait().map_err(|_| ERROR)?.is_none() {
            self.stop(start, committed)?;
            std::thread::sleep(Duration::from_millis(10));
        }
        if !child.0.wait().is_ok_and(|s| s.success()) {
            return Err(ERROR);
        }
        last.ok_or(ERROR)
    }
}

struct Task {
    check_epoch: Option<u64>,
    request: Action,
    proposal: Option<Proposal>,
    cancel: Arc<AtomicBool>,
    events: Receiver<Reply>,
    automatic: bool,
    check_after_inspect: bool,
    committing: bool,
}
impl Drop for Task {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct Frontend {
    installation: Option<Installation>,
    task: Option<Task>,
    pub status: Option<Status>,
    pub progress: Progress,
    pub generation: u64,
    pub message: String,
    online: Option<(u64, &'static str)>,
    pub checked: bool,
    pub last: i64,
    wait_for_heartbeat: bool,
    require_selected: bool,
    backoffs: Backoffs,
    network_epoch: Arc<AtomicU64>,
}

pub(super) struct Changed {
    pub message: Option<String>,
    pub checked: bool,
    pub activation: Option<bool>,
    pub installed: bool,
}
impl Frontend {
    pub fn attach(&mut self, paths: &Paths, writable: bool, last: i64) {
        self.installation = writable.then(|| Installation::identify(paths)).flatten();
        self.last = last;
    }
    pub fn gate_startup(&mut self) {
        self.wait_for_heartbeat = self.installation.is_some();
    }
    pub fn activate(&mut self, require_selected: bool) -> bool {
        self.wait_for_heartbeat = false;
        self.require_selected = require_selected;
        self.begin(Action::Activate, None, false);
        self.task
            .as_ref()
            .is_some_and(|t| t.request == Action::Activate)
    }
    pub fn activating(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|t| t.request == Action::Activate)
    }
    pub fn installing(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|t| matches!(t.request, Action::Install | Action::Continue))
    }
    pub fn library_identity(&self) -> Option<[u64; 2]> {
        Some(self.installation.as_ref()?.library)
    }
    pub fn running(&self) -> Option<&str> {
        self.installation.as_ref()?.root.file_name()?.to_str()
    }
    pub fn writing(&self) -> bool {
        self.task.as_ref().is_some_and(|t| t.proposal.is_some())
    }
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    pub fn checking(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|t| t.request == Action::Check || t.check_after_inspect)
    }

    pub fn cancellable(&self) -> bool {
        self.task.as_ref().is_some_and(|t| {
            t.request != Action::Activate && !t.committing && !t.cancel.load(Ordering::Acquire)
        })
    }
    pub fn cancel(&mut self) {
        if let Some(t) = self
            .task
            .as_ref()
            .filter(|t| t.request != Action::Activate && !t.committing)
        {
            t.cancel.store(true, Ordering::Release);
            self.progress = "正在取消".into();
        }
    }
    pub fn offer(&self, rollback: bool) -> Option<Proposal> {
        let status = self.status.as_ref()?;
        let withdraw = Some(status.selected.as_str()) != self.running();
        if let Some(target) = &status.prepared {
            if withdraw
                || status.active.as_deref() != self.running()
                || (!rollback && status.system_state != Some(SystemState::Verified))
            {
                return None;
            }
            return Some(Proposal {
                action: if rollback {
                    Action::Discard
                } else {
                    Action::Continue
                },
                proof: if rollback {
                    status.discard.clone()?
                } else {
                    status.resume.clone()?
                },
                target: target.clone(),
                bytes: if rollback { None } else { status.prepared_size },
                withdraw: rollback,
            });
        }
        if rollback {
            Some(Proposal {
                action: Action::Rollback,
                proof: status.rollback.clone()?,
                target: status.previous.clone()?,
                bytes: None,
                withdraw,
            })
        } else if !withdraw && self.current_route() {
            Some(Proposal {
                action: Action::Install,
                proof: status.install.clone()?,
                target: status.candidate.clone()?,
                bytes: status.size,
                withdraw: false,
            })
        } else {
            None
        }
    }
    pub(super) fn set_network_epoch(&mut self, epoch: Arc<AtomicU64>) {
        self.network_epoch = epoch;
    }
    fn current_route(&self) -> bool {
        self.online
            .is_none_or(|(epoch, _)| epoch == self.network_epoch.load(Ordering::Acquire))
    }
    pub(super) fn network_changed(&mut self) {
        if self.online.take().is_some() {
            self.message.clear();
        }
        if let Some(status) = &mut self.status {
            status.forget_offer();
        }
        if let Some(task) = &mut self.task {
            task.check_epoch = None;
        }
    }
    fn begin(&mut self, action: Action, proposal: Option<(Proposal, PowerSeat)>, automatic: bool) {
        if self.busy() || self.wait_for_heartbeat {
            return;
        }
        let Some(install) = self.installation.clone() else {
            return;
        };
        let (tx, events) = bounded(8);
        let cancel = Arc::new(AtomicBool::new(false));
        let check_epoch =
            (action == Action::Check).then(|| self.network_epoch.load(Ordering::Acquire));
        let job = Job {
            backoffs: self.backoffs.clone(),
            network_epoch: self.network_epoch.clone(),
            install,
            require_selected: action == Action::Activate && self.require_selected,
            request: action.clone(),
            proposal: proposal.clone(),
            cancel: cancel.clone(),
            tx,
        };
        if std::thread::Builder::new()
            .name("wdeck-release".into())
            .spawn(move || {
                job.perform();
            })
            .is_err()
        {
            self.message = "无法启动检查任务".into();
            return;
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        self.progress = match action {
            Action::Inspect => "读取本机版本",
            Action::Activate => "核验正在运行的版本",
            Action::Check => "正在检查更新",
            Action::Install => "核对更新与剩余空间",
            Action::Rollback => "正在核对本机版本",
            Action::Continue => "正在重新核对更新",
            Action::Discard => "正在撤销待办更新",
        }
        .into();
        self.message.clear();
        self.task = Some(Task {
            check_epoch,
            request: action,
            proposal: proposal.map(|(p, _)| p),
            cancel,
            events,
            automatic,
            check_after_inspect: false,
            committing: false,
        });
    }
    pub(super) fn inspect(&mut self) {
        self.begin(Action::Inspect, None, false);
    }

    pub fn request(&mut self, req: Request) {
        if let Some(t) = self.task.as_mut() {
            if req == Request::Check
                && matches!(t.request, Action::Inspect | Action::Activate)
                && !t.cancel.load(Ordering::Acquire)
            {
                t.check_after_inspect = true;
            }
            return;
        }
        if req == Request::Local {
            if self.status.is_none() {
                self.inspect();
            }
            return;
        }
        if self
            .status
            .as_ref()
            .is_some_and(|s| self.running() != Some(s.selected.as_str()) || s.prepared.is_some())
        {
            return;
        }
        self.begin(Action::Check, None, req == Request::Automatic)
    }
    pub fn submit(&mut self, proposal: &Proposal, seat: PowerSeat) {
        if self.busy()
            || self
                .offer(matches!(
                    proposal.action,
                    Action::Rollback | Action::Discard
                ))
                .as_ref()
                != Some(proposal)
        {
            self.message = CHANGED.into();
            return;
        }
        self.begin(
            proposal.action.clone(),
            Some((proposal.clone(), seat)),
            false,
        )
    }
    pub fn auto(&mut self, schedule: Schedule) {
        if self.running().is_some() && schedule.due(self.last, db::now(), !self.checked) {
            self.request(Request::Automatic);
        }
    }

    pub(super) fn poll(&mut self, allow: bool) -> Option<Changed> {
        let task = self.task.as_mut()?;
        let reply = match task.events.try_recv() {
            Ok(value) => value,
            Err(crossbeam_channel::TryRecvError::Empty) => return None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => Reply::complete(Err(ERROR), None),
        };
        let mut effect = Changed {
            message: None,
            checked: false,
            activation: None,
            installed: false,
        };
        match reply {
            Reply::Progress(..) | Reply::Stage(_) if task.cancel.load(Ordering::Acquire) => {}
            Reply::Progress(label, bytes) => {
                if let Some(n) = task.proposal.as_ref().and_then(|p| p.bytes) {
                    self.progress = Progress::measured(label, bytes, n);
                }
            }
            Reply::Stage(label) => self.progress = label.into(),
            Reply::Backoff(attempt, until) => {
                if attempt.epoch == self.network_epoch.load(Ordering::Acquire)
                    && (task.request != Action::Check || task.check_epoch == Some(attempt.epoch))
                {
                    self.backoffs.record(attempt.key, until, Instant::now());
                }
            }
            Reply::Ready(permit) => {
                let grant = allow
                    && (task.request == Action::Activate || task.proposal.is_some())
                    && !task.committing
                    && !task.cancel.load(Ordering::Acquire)
                    && !crate::STOP.load(Ordering::Acquire);
                if permit.try_send(grant).is_ok() && grant {
                    task.committing = true;
                    if task.request != Action::Activate {
                        self.progress = if task.request == Action::Discard {
                            "正在清理已下载的更新"
                        } else {
                            "正在选择启动版本"
                        }
                        .into();
                    }
                }
            }
            Reply::Complete(outcome) => {
                let Outcome { result, local } = *outcome;
                let task = self.task.take().unwrap();
                self.progress = Progress::default();
                if task.request == Action::Activate {
                    // The journal may have been durably written before the pipe closed.
                    effect.activation = Some(
                        result
                            .as_ref()
                            .ok()
                            .or_else(|| {
                                (result.as_ref().err() == Some(&ERROR))
                                    .then_some(local.as_ref())
                                    .flatten()
                            })
                            .is_some_and(|s| {
                                self.running().is_some_and(|tag| {
                                    s.active.as_deref() == Some(tag)
                                        && (!self.require_selected || s.selected == tag)
                                })
                            }),
                    );
                }
                let previous = self.status.as_ref().and_then(|s| s.candidate.clone());
                if task.request == Action::Check {
                    if task.check_epoch != Some(self.network_epoch.load(Ordering::Acquire)) {
                        self.network_changed();
                        self.message = "网络已变化，请重新检查更新".into();
                        return Some(effect);
                    }
                    self.checked = true;
                    self.last = db::now();
                    effect.checked = true;
                }
                match result {
                    Err(reason) => {
                        self.message = reason.into();
                        self.online = task
                            .check_epoch
                            .filter(|_| {
                                local.is_some() && !matches!(reason, ERROR | CANCELLED | CHANGED)
                            })
                            .map(|epoch| (epoch, reason));
                        self.status = local;
                        if task.proposal.is_some() && task.committing && reason != SEAT_CHANGED {
                            self.message = if task.request == Action::Discard {
                                "未能确认清理结果，请重新核对待办更新"
                            } else {
                                "请核对下次启动版本，切换结果需要确认"
                            }
                            .into();
                        }
                        if task.proposal.is_some() {
                            effect.message = Some(self.message.clone());
                        }
                        if task.request == Action::Install
                            && reason == CANDIDATE_CHANGED
                            && !task.committing
                        {
                            self.request(Request::Check);
                        }
                    }
                    Ok(mut status) => {
                        if task.request == Action::Inspect
                            && self.current_route()
                            && self
                                .status
                                .as_ref()
                                .is_some_and(|old| status.retain_offer(old))
                        {
                            if let Some((_, message)) = self.online {
                                self.message = message.into();
                            }
                        } else {
                            self.online = None;
                        }
                        if let Some(note) = status.preparation_note() {
                            self.message = note.into();
                            let previous = self.status.as_ref().and_then(|s| s.prepared.as_ref());
                            if task.proposal.is_some()
                                || (task.automatic && previous != status.prepared.as_ref())
                            {
                                effect.message = Some(self.message.clone());
                            }
                        } else if task.request == Action::Discard {
                            self.message = "已放弃这次更新，继续使用当前版本".into();
                            effect.message = Some(self.message.clone());
                        } else if task.proposal.is_some() {
                            effect.installed =
                                matches!(task.request, Action::Install | Action::Continue)
                                    && self.running() != Some(&status.selected);
                            self.message = if self.running() == Some(&status.selected) {
                                "已撤回，继续使用当前版本".into()
                            } else {
                                "下次进入 wDeck 生效".into()
                            };
                            effect.message = Some(self.message.clone());
                        } else if let Some(tag) = &status.candidate {
                            if task.request == Action::Check {
                                self.online = task.check_epoch.map(|epoch| (epoch, ""));
                            }
                            if task.automatic && previous.as_ref() != Some(tag) {
                                effect.message = Some("有新版本可供下载".into());
                            }
                        } else if task.request == Action::Check {
                            const CURRENT: &str = "已是最新版本";
                            self.message = CURRENT.into();
                            self.online = task.check_epoch.map(|epoch| (epoch, CURRENT));
                        }
                        self.status = Some(status);
                        if task.check_after_inspect && !task.cancel.load(Ordering::Acquire) {
                            self.request(Request::Check);
                        }
                    }
                }
            }
        }
        Some(effect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Frontend, Sender<Reply>) {
        let (sender, events) = bounded(8);
        let status = Status {
            selected: "A".into(),
            active: Some("A".into()),
            notes: None,
            channel: "test".into(),
            previous: Some("old".into()),
            rollback: Some("e".repeat(64)),
            candidate: Some("B".into()),
            install: Some("c".repeat(64)),
            size: Some(16),
            ..Default::default()
        };
        let mut f = Frontend {
            installation: Some(Installation {
                root: "releases/A".into(),
                home: "/unused".into(),
                data: "/unused".into(),
                library: [0, 0],
            }),
            status: Some(status),
            ..Default::default()
        };
        f.task = Some(Task {
            check_epoch: None,
            request: Action::Install,
            proposal: f.offer(false),
            events,
            automatic: false,
            cancel: Arc::new(AtomicBool::new(false)),
            check_after_inspect: false,
            committing: false,
        });
        (f, sender)
    }
    fn waiting() -> Status {
        serde_json::from_value(serde_json::json!({
            "selected":"A","active":"A","channel":"stable","prepared":"B","prepared_size":16,
            "update_phase":"system-required","system_state":"blocked",
            "reason":"system-recovery","continue":"b".repeat(64),"discard":"d".repeat(64)
        }))
        .unwrap()
    }

    #[test]
    fn retained_material_is_not_an_installation() {
        let (mut f, sender) = fixture();
        let status = waiting().checked().unwrap();
        let offer = f.offer(false).unwrap();
        assert!(status.matches_response(&Action::Install, Some(&offer), false, "A"));
        assert!(!status.matches_response(&Action::Install, Some(&offer), true, "A"));
        assert!(!status.matches_response(&Action::Install, Some(&offer), false, "C"));
        sender.send(Reply::complete(Ok(status), None)).unwrap();
        let change = f.poll(true).unwrap();
        assert!(!change.installed);
        assert_eq!(change.message.as_deref(), Some("需要先完成系统组件恢复"));
        assert!(f.offer(false).is_none());
        assert_eq!(f.offer(true).unwrap().action, Action::Discard);
        let status = f.status.as_mut().unwrap();
        status.update_phase = Some(UpdatePhase::Prepared);
        status.reason = None;
        status.system_state = Some(SystemState::Verified);
        let resume = f.offer(false).unwrap();
        let discard = f.offer(true).unwrap();
        assert_eq!(resume.action, Action::Continue);
        assert_eq!(discard.action, Action::Discard);
        assert_ne!(resume.proof, discard.proof);
        assert_eq!(resume.target, "B");
        assert_eq!(discard.target, "B");
        let mut response = waiting();
        response.prepared = Some("C".into());
        assert!(!response.matches_response(&Action::Continue, Some(&resume), false, "A"));
        let mut done = Status {
            selected: "B".into(),
            active: Some("A".into()),
            channel: "stable".into(),
            ..Default::default()
        };
        assert!(!done.matches_response(&Action::Continue, Some(&resume), false, "A"));
        assert!(done.matches_response(&Action::Continue, Some(&resume), true, "A"));
        assert!(!done.matches_response(&Action::Discard, Some(&discard), true, "A"));
        done.selected = "A".into();
        done.discarded = Some("B".into());
        assert!(done.matches_response(&Action::Discard, Some(&discard), true, "A"));
        assert!(!done.matches_response(&Action::Discard, Some(&discard), false, "A"));
        assert!(!done.matches_response(&Action::Inspect, None, false, "A"));
    }

    #[test]
    fn local_refresh_retains_only_the_same_online_conclusion() {
        fn reply(f: &mut Frontend, action: Action, result: Result<Status>, local: Option<Status>) {
            let (mut worker, sender) = fixture();
            let mut task = worker.task.take().unwrap();
            task.check_epoch =
                (action == Action::Check).then_some(f.network_epoch.load(Ordering::Acquire));
            task.request = action;
            task.proposal = None;
            f.task = Some(task);
            f.message.clear();
            sender.send(Reply::complete(result, local)).unwrap();
            f.poll(false).unwrap();
        }
        for failure in [false, true] {
            let (mut f, _) = fixture();
            let mut local = f.status.clone().unwrap();
            local.candidate = None;
            local.install = None;
            local.size = None;
            let check = || {
                if failure {
                    Err(reason("source"))
                } else {
                    Ok(local.clone())
                }
            };
            let expected = if failure {
                reason("source")
            } else {
                "已是最新版本"
            };
            reply(&mut f, Action::Check, check(), Some(local.clone()));
            assert_eq!(f.message, expected);
            reply(&mut f, Action::Inspect, Ok(local.clone()), None);
            assert_eq!(f.message, expected);
            assert!(f.offer(false).is_none());
            let mut changed = local.clone();
            changed.channel = "other".into();
            reply(&mut f, Action::Inspect, Ok(changed), None);
            assert!(f.message.is_empty());
            reply(&mut f, Action::Check, check(), Some(local.clone()));
            f.network_changed();
            assert!(f.message.is_empty());
            reply(&mut f, Action::Inspect, Err(ERROR), None);
            assert_eq!(f.message, ERROR);
            reply(&mut f, Action::Inspect, Ok(local), None);
            assert!(f.message.is_empty());
        }
    }

    #[test]
    fn local_inspection_preserves_only_a_matching_signed_offer() {
        for change in [
            "none", "channel", "active", "serial", "source", "proof", "prepared",
        ] {
            let (mut f, events) = fixture();
            let task = f.task.as_mut().unwrap();
            task.request = Action::Inspect;
            task.proposal = None;
            let mut fresh = f.status.clone().unwrap();
            fresh.candidate = None;
            fresh.size = None;
            fresh.install = None;
            match change {
                "channel" => fresh.channel = "other".into(),
                "active" => fresh.active = Some("X".into()),
                "serial" => fresh.selected_serial = Some(7),
                "source" => fresh.source_kind = Some(SourceKind::Github),
                "proof" => fresh.rollback = Some("a".repeat(64)),
                "prepared" => fresh = waiting(),
                _ => {}
            }
            events.send(Reply::complete(Ok(fresh), None)).unwrap();
            let effect = f.poll(false).unwrap();
            assert!(!effect.checked && !effect.installed && effect.message.is_none());
            assert_eq!(f.offer(false).is_some(), change == "none", "{change}");
            assert_eq!(f.last, 0);
        }
    }

    #[test]
    fn online_checks_coalesce_behind_inspect_and_do_not_replace_retained_material() {
        let (mut f, events) = fixture();
        let task = f.task.as_mut().unwrap();
        task.request = Action::Inspect;
        task.proposal = None;
        for _ in 0..3 {
            f.request(Request::Check);
            f.inspect();
            assert!(f.checking());
        }
        events.send(Reply::complete(Ok(waiting()), None)).unwrap();
        f.poll(false).unwrap();
        assert!(!f.busy());
        f.request(Request::Automatic);
        f.request(Request::Check);
        assert!(!f.busy());
        assert!(f.offer(false).is_none());
        assert_eq!(f.offer(true).unwrap().action, Action::Discard);
    }

    #[test]
    fn interrupted_discard_never_offers_install_or_rollback() {
        let (mut f, _) = fixture();
        let mut status = waiting();
        status.resume = None;
        status.reason = None;
        status.system_state = None;
        status.prepared_size = None;
        status.update_phase = Some(UpdatePhase::Discarding);
        f.status = Some(status.checked().unwrap());
        assert!(f.offer(false).is_none());
        assert_eq!(f.offer(true).unwrap().action, Action::Discard);
    }

    #[test]
    fn version_details_are_optional_typed_and_do_not_imply_a_target() {
        let old = serde_json::json!({"selected":"A","channel":"stable"});
        let parse = |value| serde_json::from_value::<Status>(value).ok()?.checked().ok();
        assert!(parse(old.clone()).unwrap().selected_serial.is_none());
        for (key, invalid) in [
            ("source_kind", serde_json::json!("/example")),
            ("relogin_required", serde_json::json!("true")),
            ("selected_serial", serde_json::json!(0)),
            ("selected_serial", serde_json::json!(u64::MAX)),
            ("candidate_serial", serde_json::json!(1)),
        ] {
            let mut value = old.clone();
            value[key] = invalid;
            assert!(parse(value).is_none());
        }
    }

    #[test]
    fn retained_status_requires_a_complete_unambiguous_decision() {
        let mut ready = waiting();
        ready.update_phase = Some(UpdatePhase::Prepared);
        ready.system_state = Some(SystemState::Verified);
        ready.reason = None;
        assert_eq!(
            ready.checked().unwrap().preparation_note(),
            Some("更新已下载，可以继续安装")
        );
        for mutate in [
            (|s: &mut Status| s.resume = None) as fn(&mut Status),
            |s| s.prepared_size = None,
            |s| s.prepared_size = Some(0),
            |s| s.discard = s.resume.clone(),
            |s| s.discard = Some("invalid".into()),
            |s| s.system_state = Some(SystemState::Verified),
            |s| s.prepared = Some(s.selected.clone()),
            |s| s.active = Some("other".into()),
            |s| s.update_phase = None,
            |s| s.reason = None,
            |s| s.prepared = None,
            |s| s.discarded = Some("B".into()),
            |s| {
                s.candidate = Some("C".into());
                s.install = Some("e".repeat(64));
                s.size = Some(128);
            },
        ] {
            let mut status = waiting();
            mutate(&mut status);
            assert!(status.checked().is_err());
        }
    }

    #[test]
    fn activation_is_independent_of_automatic_checks() {
        let (mut frontend, events) = fixture();
        let task = frontend.task.as_mut().unwrap();
        task.proposal = None;
        task.request = Action::Activate;
        assert!(!frontend.cancellable());
        let (give, take) = bounded(1);
        events.send(Reply::Ready(give)).unwrap();
        frontend.poll(false);
        assert!(!take.recv().unwrap());
        let mut local = frontend.status.clone().unwrap();
        local.active = Some("A".into());
        events
            .send(Reply::complete(Err(SEAT_CHANGED), Some(local)))
            .unwrap();
        assert_eq!(frontend.poll(true).unwrap().activation, Some(false));
        frontend.gate_startup();
        frontend.request(Request::Check);
        assert!(!frontend.busy());
    }

    #[test]
    fn each_attempt_checks_the_current_route_without_forgetting_previous_limits() {
        let (mut f, events) = fixture();
        let now = Instant::now();
        let until = now + Duration::from_secs(60);
        let direct = NetworkRoute::default();
        let proxy = NetworkRoute::Http {
            endpoint: "http://proxy.example.com:8080".parse().unwrap(),
            no_proxy: String::new(),
        };
        let attempt = f.backoffs.admit(&proxy, 0, now).unwrap();
        assert!(!attempt.key.contains("proxy.example.com"));
        events.send(Reply::Backoff(attempt, until)).unwrap();
        f.poll(true);
        f.network_changed();
        let snapshot = f.backoffs.clone();
        assert!(snapshot.admit(&direct, 1, now).is_ok());
        assert_eq!(
            snapshot.admit(&proxy, 2, now).err(),
            Some(reason("rate-limit"))
        );
        assert!(snapshot.admit(&proxy, 2, until).is_ok());
    }

    #[test]
    fn backoff_history_is_bounded_and_expires() {
        let now = Instant::now();
        let mut limits = Backoffs::default();
        for i in 0..=Backoffs::MAX {
            limits.record(i.to_string(), now + Duration::from_secs(i as u64 + 1), now);
        }
        assert_eq!(limits.0.len(), Backoffs::MAX);
        assert!(!limits.0.iter().any(|(key, _)| key == "0"));
        let later = now + Duration::from_secs(100);
        limits.record("old".into(), now, later);
        assert!(limits.0.is_empty());
    }

    #[test]
    fn stale_check_cannot_publish_or_throttle_even_before_network_signal_is_handled() {
        for signal in [false, true] {
            let (mut f, events) = fixture();
            let epoch = Arc::new(AtomicU64::new(7));
            f.set_network_epoch(epoch.clone());
            let task = f.task.as_mut().unwrap();
            task.request = Action::Check;
            task.proposal = None;
            task.check_epoch = Some(7);
            task.automatic = true;
            let now = Instant::now();
            let attempt = f.backoffs.admit(&NetworkRoute::default(), 7, now).unwrap();
            events
                .send(Reply::Backoff(attempt, now + Duration::from_secs(60)))
                .unwrap();
            let mut stale = f.status.clone().unwrap();
            stale.candidate = Some("C".into());
            events.send(Reply::complete(Ok(stale), None)).unwrap();
            if signal {
                f.network_changed();
            } else {
                epoch.fetch_add(2, Ordering::AcqRel);
            }
            f.poll(true);
            assert!(f.backoffs.0.is_empty());
            let effect = f.poll(true).unwrap();
            assert!(!effect.checked && effect.message.is_none());
            assert!(!f.checked && f.last == 0);
            assert!(f.offer(false).is_none());
            assert!(f.offer(true).is_some());
        }
    }

    #[test]
    fn changed_network_preserves_local_and_rollback_results() {
        for action in [Action::Inspect, Action::Rollback] {
            let (mut f, events) = fixture();
            let rollback = action == Action::Rollback;
            let proposal = if rollback { f.offer(true) } else { None };
            let task = f.task.as_mut().unwrap();
            task.request = action;
            task.proposal = proposal;
            task.committing = rollback;
            let mut result = f.status.take().unwrap();
            if rollback {
                result.selected = "old".into();
            }
            events.send(Reply::complete(Ok(result), None)).unwrap();
            f.network_epoch.fetch_add(1, Ordering::AcqRel);
            f.network_changed();
            let change = f.poll(true).unwrap();
            assert_eq!(change.message.is_some(), rollback);
            assert_eq!(
                f.status.unwrap().selected,
                if rollback { "old" } else { "A" }
            );
        }
    }

    #[test]
    fn proof_and_grant_are_bound_to_the_proposal() {
        let (mut f, sender) = fixture();
        assert!(f.writing());
        let stale = f.offer(false).unwrap();
        let (give, take) = bounded(1);
        sender.send(Reply::Ready(give)).unwrap();
        f.poll(false);
        assert!(!take.recv().unwrap());
        f.cancel();
        let (give, take) = bounded(1);
        sender.send(Reply::Ready(give)).unwrap();
        f.poll(true);
        assert!(!take.recv().unwrap());
        let mut local = f.status.clone().unwrap();
        local.candidate = None;
        local.install = None;
        local.size = None;
        sender
            .send(Reply::complete(Err(CANCELLED), Some(local)))
            .unwrap();
        f.poll(true);
        assert!(!f.writing());
        assert!(f.offer(true).is_some());
        f.submit(
            &stale,
            crate::scene::SeatEvidence::new(false).power_seat().unwrap(),
        );
        assert_eq!(f.message, CHANGED);
        assert!(!f.busy());
    }
    #[test]
    fn committed_task_cannot_be_cancelled_or_reentered() {
        let (mut f, sender) = fixture();
        let (give, take) = bounded(1);
        sender.send(Reply::Ready(give)).unwrap();
        f.poll(true);
        assert!(take.recv().unwrap());
        f.cancel();
        assert!(!f.cancellable());
        assert!(!f.task.as_ref().unwrap().cancel.load(Ordering::Acquire));
        let (give, take) = bounded(1);
        sender.send(Reply::Ready(give)).unwrap();
        f.poll(true);
        assert!(!take.recv().unwrap());
        let mut switched = f.status.take().unwrap();
        switched.previous = Some("A".into());
        switched.selected = "B".into();
        f.network_epoch.fetch_add(1, Ordering::AcqRel);
        f.network_changed();
        sender.send(Reply::complete(Ok(switched), None)).unwrap();
        assert!(f.poll(true).unwrap().message.is_some());
        assert!(f.offer(false).is_none());
        assert!(f.offer(true).unwrap().withdraw);
        f.request(Request::Automatic);
        assert!(!f.busy());
    }

    #[test]
    fn automatic_check_notifies_once_and_never_installs() {
        let (mut f, sender) = fixture();
        let task = f.task.as_mut().unwrap();
        task.automatic = true;
        task.proposal = None;
        task.request = Action::Check;
        task.check_epoch = Some(0);
        let status = f.status.take().unwrap();
        sender.send(Reply::complete(Ok(status), None)).unwrap();
        let change = f.poll(true).unwrap();
        assert!(change.checked && change.message.is_some());
        assert!(!f.busy());
        f.auto(Schedule::Startup);
        assert!(!f.busy());
        let mut invalid = f.status.take().unwrap();
        invalid.candidate = Some("outside/root".into());
        assert!(invalid.checked().is_err());
    }
}
