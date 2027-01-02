//! Downloads run under a live management instance. No run permit survives a
//! restart. The record owns the destination and attempt, the worker only a file.
use super::*;
use http_download_engine as http;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wdeck_storage::downloads::{safe_name, Destination, Plan, Published, Recovery, Stage};

pub(crate) mod firefox;
pub(crate) mod notices;
#[cfg(test)]
mod persistence_tests;
mod queue;
mod replies;
mod store;
#[cfg(test)]
mod tests;
pub(crate) mod transfer;
pub(crate) mod work;
pub(super) use store::install as install_schema;
pub(crate) use store::Link;

const MAX_OPEN: usize = 64;
const HISTORY: usize = 200;
const MAX_SIZE: u64 = 1 << 40;
const MAX_CHECKPOINT: usize = 164_228;

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Config {
    pub directory: Option<Destination>,
    pub simultaneous: usize,
    pub limit_mib: u32,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            directory: None,
            simultaneous: 2,
            limit_mib: 0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Problem {
    Offline,
    Network,
    NoSpace,
    Volume,
    Changed,
    Missing,
    Link,
    Proxy,
    Disk,
    Review,
    Restart,
    RequestUsed,
    Destination,
    Invalid,
    Error,
    Denied,
    Save,
}
impl Problem {
    pub fn label(self) -> &'static str {
        match self {
            Self::Offline => "等待网络",
            Self::Network => "网络连接失败",
            Self::NoSpace => "空间不足",
            Self::Volume => "等待存储设备",
            Self::Changed => "存储设备或目录已变化",
            Self::Missing => "文件已移动或删除",
            Self::Link => "请更换链接",
            Self::Proxy => "代理不可用",
            Self::Disk => "无法写入文件",
            Self::Review => "文件待核实",
            Self::Restart => "需从头下载",
            Self::RequestUsed => "单次请求已使用",
            Self::Destination => "请重新选择目录",
            Self::Invalid => "服务器响应异常",
            Self::Error => "下载失败",
            Self::Denied => "无法访问文件",
            Self::Save => "进度未能保存",
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Record {
    pub id: Uuid,
    pub created: i64,
    pub completed: Option<i64>,
    pub attempt: u64,
    pub site: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiator: Option<String>,
    pub name: String,
    pub manual: bool,
    pub replay: bool,
    pub dest: Destination,
    // Query-bearing links never enter the library. The source digest allows
    // returning the same signed URL without disclosing it to a client.
    pub source: [u8; 32],
    pub plain: Option<String>,
    pub issued: bool,
    #[serde(default)]
    pub direct: bool,
    pub bytes: u64,
    pub total: Option<u64>,
    pub workers: usize,
    pub resumable: bool,
    pub problem: Option<Problem>,
    pub stage: Option<Stage>,
    pub obsolete: Option<Stage>,
    pub seal: Option<Box<wdeck_storage::downloads::Seal>>,
    pub plan: Option<Plan>,
    pub published: Option<Published>,
    pub remove: bool,
    pub fallback: bool,
}

#[derive(Default)]
struct Rate {
    samples: VecDeque<(Instant, u64)>,
}
impl Rate {
    fn sample(&mut self, n: u64) {
        let now = Instant::now();
        if self.samples.back().is_some_and(|(_, last)| *last > n) {
            self.samples.clear()
        }
        self.samples.push_back((now, n));
        while self.samples.len() > 32
            || self
                .samples
                .front()
                .is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_secs(4))
        {
            self.samples.pop_front();
        }
    }
    fn read(&self) -> u64 {
        let (Some((a, n)), Some((b, m))) = (self.samples.front(), self.samples.back()) else {
            return 0;
        };
        let dt = b.duration_since(*a);
        if dt < Duration::from_millis(350) || b.elapsed() > Duration::from_secs(3) {
            return 0;
        }
        ((*m - *n) as f64 / dt.as_secs_f64()) as u64
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Idle,
    Opening,
    Fetch,
    Stopping,
    Plan,
    Publish,
    Recover,
    Remove,
    Verify,
}
pub(crate) struct Task {
    pub record: Record,
    url: Option<String>,
    checkpoint: Option<Vec<u8>>,
    sequence: u64,
    permit: bool,
    op: Op,
    token: u64,
    wait: Option<Instant>,
    retries: u8,
    rate: Rate,
    progress: u64,
    pub shortage: u64,
    pub priority: u64,
    dirty: bool,
    interrupted: bool,
    available: u64,
    recovered: bool,
    resumed: bool,
}
impl Task {
    pub fn id(&self) -> Uuid {
        self.record.id
    }
    pub fn done(&self) -> bool {
        self.record.published.is_some()
    }
    pub fn live(&self) -> bool {
        self.permit && !self.done() && !self.record.remove
    }
    pub fn active(&self) -> bool {
        self.op != Op::Idle
    }
    pub fn finishing(&self) -> bool {
        matches!(self.op, Op::Publish | Op::Recover | Op::Plan)
            || self.record.plan.is_some()
            || self.record.seal.is_some()
    }
    fn maintenance(&self) -> Option<Op> {
        if self.record.plan.is_some() && !self.recovered {
            Some(Op::Recover)
        } else if self.record.remove
            && !matches!(
                self.record.problem,
                Some(Problem::Changed | Problem::Review)
            )
        {
            Some(Op::Remove)
        } else {
            None
        }
    }

    pub fn exit_detail(&self) -> Option<&'static str> {
        if self.done() || self.record.remove || self.finishing() && !self.live() {
            return None;
        }
        let transient = self.record.plain.is_none() && self.has_url();
        if !self.live() && !transient {
            return None;
        }
        Some(if self.finishing() {
            "暂停保存，已下载的文件会保留"
        } else if !self.record.replay && self.record.issued {
            "单次请求已使用，中断后需要新链接并从头下载"
        } else if self.needs_reset() && transient {
            "尚无可用断点，需要重新提供链接并从头下载"
        } else if self.needs_reset() {
            "尚无可用断点，中断后需要从头下载"
        } else if transient && !self.record.replay {
            "单次请求尚未发出，继续下载时需重新提供临时链接"
        } else if transient {
            "临时链接不会保存，继续下载时需重新提供"
        } else if !self.record.replay {
            "暂停单次下载，尚未发出请求"
        } else {
            "暂停下载，保留已保存的进度"
        })
    }
    pub fn speed(&self) -> u64 {
        if self.op == Op::Fetch {
            self.rate.read()
        } else {
            0
        }
    }
    pub fn bytes(&self) -> u64 {
        self.progress.max(self.record.bytes)
    }
    pub fn status(&self) -> &'static str {
        if self.record.remove {
            return self.record.problem.map_or("正在清理", Problem::label);
        }
        if self.op == Op::Stopping {
            return "正在暂停";
        }
        if self.finishing() && self.active() {
            return "正在保存";
        }
        if let Some(p) = self.record.problem {
            return p.label();
        }
        if self.done() {
            return "已完成";
        }
        if !self.permit {
            return "已暂停";
        }
        if self.wait.is_some() {
            return "稍后重试";
        }
        match self.op {
            Op::Opening => "正在连接",
            Op::Fetch if self.speed() > 0 || self.bytes() > 0 => "下载中",
            Op::Fetch => "正在连接",
            _ => "排队中",
        }
    }
    pub fn needs_reset(&self) -> bool {
        let r = &self.record;
        if r.plan.is_some() || r.seal.is_some() {
            return false;
        }
        r.issued && (!r.replay || self.checkpoint.is_none() || r.fallback)
            || matches!(
                r.problem,
                Some(Problem::Restart | Problem::RequestUsed | Problem::Invalid)
            )
    }
    pub fn resumable(&self) -> bool {
        self.record.resumable && !self.record.fallback
    }
    fn origin(&self) -> Option<&str> {
        // All task URLs have passed Url::parse and are in canonical form.
        let url = self.url.as_deref()?;
        let host = url.split_once("://")?.1;
        Some(&url[..url.len() - host.len() + host.find('/')?])
    }
    pub fn has_url(&self) -> bool {
        self.url.is_some()
    }
    pub fn needs_link(&self) -> bool {
        self.record.seal.is_none()
            && self.record.plan.is_none()
            && (!self.has_url() || self.record.problem == Some(Problem::Link))
    }
    fn fail(&mut self, p: Problem) {
        self.permit = false;
        self.wait = None;
        self.record.problem = Some(p);
        self.dirty = true
    }
    fn stopped(&mut self) {
        self.op = Op::Idle;
        self.rate.samples.clear();
        self.progress = self.record.bytes;
    }
    fn from_saved(mut record: Record, checkpoint: Option<Vec<u8>>) -> Self {
        let sequence = checkpoint
            .as_ref()
            .and_then(|c| http::Checkpoint::decode(c).ok())
            .map_or(0, |cp| cp.sequence());
        if record.issued
            && !record.replay
            && !record.remove
            && record.published.is_none()
            && record.plan.is_none()
            && record.seal.is_none()
        {
            record.problem = Some(Problem::RequestUsed)
        }
        let url = record.plain.clone();
        let progress = record.bytes;
        Self {
            record,
            url,
            checkpoint,
            sequence,
            permit: false,
            op: Op::Idle,
            token: 0,
            wait: None,
            retries: 0,
            rate: Rate::default(),
            progress,
            shortage: 0,
            priority: 0,
            dirty: false,
            interrupted: false,
            available: 0,
            recovered: false,
            resumed: false,
        }
    }
}

pub(crate) struct State {
    pub tasks: Vec<Task>,
    pub config: Config,
    pub live: bool,
    pub closing: bool,
    pool: Option<transfer::Pool>,
    pub events: Receiver<transfer::Event>,
    pub io: Receiver<work::Report>,
    tx: Sender<work::Report>,
    next: u64,
    sleeping: bool,
    changed: bool,
    pub locations: usize,
    // The worker exits when idle, but server-requested cooldowns still apply.
    cooldowns: std::collections::HashMap<String, Instant>,
}
impl State {
    pub fn resting(&self) -> bool {
        !self.changed && self.settled()
    }
    pub fn pending_write(&self) -> bool {
        self.tasks.iter().any(|t| {
            t.dirty
                || matches!(t.op, Op::Plan | Op::Publish | Op::Recover | Op::Remove)
                || t.maintenance().is_some()
        })
    }
    pub fn drained(&self) -> bool {
        self.settled() && self.pool.as_ref().is_none_or(transfer::Pool::idle)
    }
    fn settled(&self) -> bool {
        !self
            .tasks
            .iter()
            .any(|t| t.dirty || t.live() || t.active() || t.maintenance().is_some())
    }
    pub fn count(&self) -> usize {
        self.tasks.iter().filter(|t| t.live()).count()
    }
    pub fn busy(&self) -> bool {
        self.tasks.iter().any(|t| t.active() && t.op != Op::Verify)
    }
    pub fn get(&self, id: Uuid) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id() == id)
    }
    pub fn speed(&self) -> u64 {
        self.tasks.iter().map(Task::speed).sum()
    }
    fn token(&mut self) -> u64 {
        self.next = self.next.checked_add(1).expect("token overflow");
        self.next
    }
    fn pool(&mut self) -> &transfer::Pool {
        self.pool.get_or_insert_with(|| {
            let (pool, rx) = transfer::Pool::new();
            self.events = rx;
            pool.limits(self.config.limits());
            pool
        })
    }
    pub fn update_config(&mut self, db: &Connection, config: Config) -> Result<()> {
        ensure!((1..=4).contains(&config.simultaneous) && config.limit_mib <= 1024);
        ensure!(
            db::save_preference(db, "downloads", &config)?,
            "未能保存下载设置"
        );
        if let Some(pool) = &self.pool {
            pool.limits(config.limits());
        }
        self.config = config;
        Ok(())
    }
}
impl Config {
    fn limits(&self) -> http::Limits {
        http::Limits {
            bytes_per_second: (self.limit_mib > 0).then_some(u64::from(self.limit_mib) << 20),
            ..Default::default()
        }
    }
}
