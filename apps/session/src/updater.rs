//! Update workers report facts only. Authorization, UI and SQLite stay with the session.
use super::*;
pub(super) mod banana;
mod client;
pub(super) mod frontend;
mod jobs;
pub(super) use steam::Pending as SteamRestart;
mod refresh;
pub(super) mod shortcut;
use pages::{View, UPDATES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{atomic::AtomicU64, Arc};
use steam::Phase;
use wdeck_device::armada as os;
use wdeck_launcher::steam_update as steam;
use wdeck_proxy::{Route as NetworkRoute, Scope};

pub(super) const SYSTEM: &str = "updates.armada";
pub(super) const CLIENT: &str = "updates.client";
pub(super) const FRONTEND: &str = "updates.frontend";
const SETUP: &str = "updates.setup";
pub(super) const BANANA: &str = "updates.banana";

/// A deep link selects a service or an installation, never a proposal or a grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Destination {
    Resume,
    Work(u64),
    Armada,
    Steam,
    Frontend,
    Components,
    Shortcut,
    Banana,
    Runner {
        install: uuid::Uuid,
        position: u64,
        readiness: RunnerReadiness,
        play: bool,
    },
}

impl Destination {
    pub(super) fn component(id: &str, armada: bool) -> Option<Self> {
        match id {
            SYSTEM if armada => Some(Self::Armada),
            CLIENT => Some(Self::Steam),
            FRONTEND => Some(Self::Frontend),
            SETUP if armada => Some(Self::Components),
            BANANA => Some(Self::Banana),
            _ => None,
        }
    }
}

const DAY: i64 = 86_400_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Screen {
    Hub,
    Armada,
    Steam,
    Frontend,
    Banana(Option<uuid::Uuid>, uuid::Uuid),
    BananaInstall(Box<banana::Proposal>),
    BananaPrepare(Box<banana::Prepare>),
    PrepareFrontend(frontend::Proposal),
    FrontendNotes,
    Components,
    Maintenance,
    Shortcut(shortcut::State),
    SwitchCore,
    Advanced,
    ArmadaAdvanced,
    FrontendAdvanced,
    BananaAdvanced,
    Preferences,
    Confirm(Box<Proposal>),
    RestartSteam(Box<SteamRestart>),
    Reboot(Reboot),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Reboot {
    Armada(Box<os::Local>),
}

#[derive(Default)]
pub(super) struct Progress {
    pub label: String,
    pub units: Option<(u64, u64)>,
}

impl<T: Into<String>> From<T> for Progress {
    fn from(label: T) -> Self {
        Self {
            label: label.into(),
            units: None,
        }
    }
}

impl Progress {
    fn measured(label: &str, done: u64, total: u64) -> Self {
        Self {
            label: label.into(),
            units: Some((done, total)),
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Proposal {
    pub local: os::Local,
    pub action: os::Action,
    pub key: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum Schedule {
    Off,
    Startup,
    #[default]
    Daily,
    Weekly,
}
impl Schedule {
    pub const ALL: [Self; 4] = [Self::Off, Self::Startup, Self::Daily, Self::Weekly];
    fn due(self, last: i64, now: i64, first: bool) -> bool {
        match self {
            Self::Off => false,
            Self::Startup => first,
            Self::Daily | Self::Weekly => {
                last <= 0
                    || last > now
                    || now - last >= if self == Self::Daily { DAY } else { 7 * DAY }
            }
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Cache<T> {
    key: String,
    at: i64,
    result: T,
}
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    schedule: Schedule,
    notify: bool,
    system: Option<Cache<os::Candidate>>,
    client: Option<Cache<u64>>,
    deployment: Option<String>,
    last_frontend: i64,
    last_banana: i64,
    setup_offered: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            schedule: Schedule::Daily,
            notify: true,
            system: None,
            client: None,
            deployment: None,
            last_frontend: 0,
            last_banana: 0,
            setup_offered: false,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Request {
    Local,
    Check,
    Recheck,
    Automatic,
}
pub(super) struct Source<L> {
    pub local: Option<L>,
    pub key: String,
    pub error: String,
    pending: Option<Request>,
    retry: Option<Request>,
    last_attempt: i64,
    checked_this_boot: bool,
    epoch: Arc<AtomicU64>,
    generation: u64,
    started: u64,
}
impl<L> Default for Source<L> {
    fn default() -> Self {
        Self {
            local: None,
            key: String::new(),
            error: String::new(),
            pending: None,
            retry: None,
            last_attempt: 0,
            checked_this_boot: false,
            epoch: Default::default(),
            generation: 0,
            started: 0,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
enum ProbeResult {
    Ignore,
    Retry(Request),
    Applied {
        save: bool,
        proxy: Option<(String, bool)>,
    },
}

impl<L> Source<L> {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn checking(&self) -> bool {
        self.pending.is_some_and(|r| r != Request::Local)
            || self.retry.is_some_and(|r| r != Request::Local)
    }
    fn begin(&mut self, req: Request) -> bool {
        if let Some(old) = self.pending {
            if old == Request::Local && req != Request::Local && self.retry != Some(Request::Check)
            {
                self.retry = Some(req);
            }
            return false;
        }
        self.started = self.epoch.load(Ordering::Acquire);
        self.generation = self.generation.wrapping_add(1);
        self.pending = Some(req);
        if self.checking() {
            self.error.clear();
            self.checked_this_boot = true;
            self.last_attempt = db::now();
        }
        true
    }
    fn invalidate(&mut self) {
        self.key.clear();
        self.error.clear();
        if let Some(pending) = self.pending {
            self.retry = Some(match (pending, self.retry) {
                (_, Some(Request::Check)) => Request::Check,
                (Request::Check, _) => Request::Recheck,
                _ => Request::Local,
            });
        } else {
            // A route lookup can still be in flight without a pending probe.
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn restore_key<T>(&mut self, binding: Option<(u64, String)>, cache: Option<&Cache<T>>) {
        let Some((generation, key)) = binding else {
            return;
        };
        if self.generation == generation
            && !self.busy()
            && self.local.is_some()
            && self.key.is_empty()
            && cache.is_some_and(|c| c.key == key)
        {
            self.key = key;
        }
    }

    fn accept<T>(
        &mut self,
        generation: u64,
        cache: &mut Option<Cache<T>>,
        r: Report<L, T>,
    ) -> ProbeResult
    where
        L: PartialEq,
    {
        if generation != self.generation || !self.busy() {
            return ProbeResult::Ignore;
        }
        let checking = self.pending != Some(Request::Local);
        if checking && self.started != self.epoch.load(Ordering::Acquire) {
            self.invalidate();
        }
        self.pending = None;
        if let Some(req) = self.retry.take() {
            return ProbeResult::Retry(req);
        }
        if !checking && r.key.is_empty() && r.online.is_ok() {
            if self.local != r.local {
                self.key.clear();
                self.error.clear();
            }
            self.local = r.local;
            return ProbeResult::Applied {
                save: false,
                proxy: None,
            };
        }
        let new_key = r.key;
        if self.key != new_key {
            self.error.clear();
        }
        self.key = new_key;
        self.local = r.local;
        if !self.key.is_empty() && cache.as_ref().is_some_and(|c| c.key != self.key) {
            *cache = None;
        }
        let proxy = r.proxy.filter(|_| checking && !self.key.is_empty());
        match r.online {
            Err(error) => self.error = error,
            Ok(Some(result)) => {
                self.error.clear();
                *cache = Some(Cache {
                    key: self.key.clone(),
                    at: db::now(),
                    result,
                });
                return ProbeResult::Applied {
                    save: checking,
                    proxy,
                };
            }
            Ok(None) => {}
        }
        ProbeResult::Applied { save: false, proxy }
    }
}
struct Report<L, T> {
    local: Option<L>,
    key: String,
    online: Result<Option<T>, String>,
    proxy: Option<(String, bool)>,
}
fn route(scope: Scope) -> Result<NetworkRoute, String> {
    wdeck_proxy::network::route(scope).map_err(|_| "代理配置不可用，请在网络代理中重新选择".into())
}
fn identity(source: &str, r: &NetworkRoute) -> String {
    let mut h = Sha256::new();
    h.update(source);
    h.update([0]);
    h.update(serde_json::to_vec(r).expect("serializable route"));
    format!("{:x}", h.finalize())
}
fn client_key(l: &steam::Local) -> String {
    format!("{}|{}", l.manifest(), l.version)
}

fn system_key(l: &os::Local) -> String {
    format!(
        "{}|{}|{}|{:?}|{:?}|{}",
        l.repository, l.digest, l.channel, l.pending, l.pending_digest, l.rollback
    )
}
fn probe<L: PartialEq, T>(
    local: impl Fn() -> Result<L, String>,
    network: impl Fn() -> Result<NetworkRoute, String>,
    source: impl Fn(&L) -> String,
    req: Request,
    check: impl Fn(&L, &NetworkRoute) -> (Result<T, String>, Option<bool>),
) -> Report<L, T> {
    let mut retried = req != Request::Check;
    loop {
        let current = match local() {
            Ok(value) => value,
            Err(error) => {
                return Report {
                    local: None,
                    key: String::new(),
                    online: Err(error),
                    proxy: None,
                }
            }
        };
        if req == Request::Local {
            return Report {
                local: Some(current),
                key: String::new(),
                online: Ok(None),
                proxy: None,
            };
        }
        let route = match network() {
            Ok(value) => value,
            Err(error) => {
                return Report {
                    local: Some(current),
                    key: String::new(),
                    online: Err(error),
                    proxy: None,
                }
            }
        };
        let key = identity(&source(&current), &route);
        let (result, connected) = check(&current, &route);
        let live = local();
        if live.as_ref() == Ok(&current) && network().as_ref() == Ok(&route) {
            return Report {
                local: Some(current),
                key,
                online: result.map(Some),
                proxy: connected
                    .zip(route.endpoint())
                    .map(|(ok, ep)| (ep.authority().to_owned(), ok)),
            };
        }
        // Only repeat a read-only check once if its source changed while it
        // was in flight. The new versions and route must still agree after it.
        if retried {
            return Report {
                local: live.ok(),
                key: String::new(),
                online: Err("版本、通道或代理正在变化，请稍后检查".into()),
                proxy: None,
            };
        }
        retried = true;
    }
}
// Match a previous online result without delaying the local status probe.
#[derive(Default)]
struct Rebind {
    revision: u64,
    pending: bool,
}
struct Keys {
    revision: u64,
    epoch: u64,
    system: Option<(u64, String)>,
    client: Option<(u64, String)>,
}

enum Reply {
    Shortcut(shortcut::State),
    Keys(Keys),
    System(u64, os::Service, Box<Report<os::Local, os::Candidate>>),
    Steam(u64, Box<client::Inspection>),
    Accepted(u64, Result<os::Receipt, String>),
    Job(u64, Result<Option<os::Job>, String>, jobs::Activity),
    Log(u64, Option<(Phase, Box<steam::Watch>)>),
}
pub(super) struct Center {
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    pub system: Source<os::Local>,
    pub frontend: frontend::Frontend,
    pub shortcut: shortcut::State,
    pub banana: banana::State,
    pub client: Source<steam::Local>,
    prefs: Preferences,
    pub writable: bool,
    armada: bool,
    warmup: bool,
    rebind: Rebind,
    routes_changed: bool,
    last_receipt: Instant,
    next_auto: Instant,
    next_job: Option<Instant>,
    polling: bool,
    submitting: bool,
    work_epoch: u64,
    expected: Option<jobs::Pending>,
    handoff: jobs::Handoff,
    unresolved: bool,
    external: bool,
    pub reboot_check: pages::power::RebootCheck,
    pub armada_service: os::Service,
    pub job: Option<os::Job>,
    pub job_error: String,
    missed_boot: Option<String>,
    observation: client::Observation,
    pub steam_status: steam::Status,
    pub phase: Option<Phase>,
    pub restart: Option<(Instant, Box<SteamRestart>)>,
}
impl Center {
    pub fn new(db: &rusqlite::Connection, managed: bool) -> Self {
        Self::for_platform(db, managed, update_guard::armada_supported())
    }

    fn for_platform(db: &rusqlite::Connection, managed: bool, armada: bool) -> Self {
        let (tx, rx) = bounded(8);
        let now = Instant::now();
        let writable = managed && !enabled("WDECK_TRIAL");
        let prefs: Preferences = db::preference(db, "update_center")
            .ok()
            .flatten()
            .unwrap_or_default();
        let recovery = db::preference::<Option<jobs::Pending>>(db, jobs::JOURNAL);
        let invalid = armada && writable && recovery.is_err();
        let expected = recovery
            .ok()
            .flatten()
            .flatten()
            .filter(|_| armada && writable);
        let system = Source {
            last_attempt: prefs.system.as_ref().map_or(0, |c| c.at),
            ..Source::default()
        };
        // An old Steam receipt is usable only after the current source and
        // network route match. It must not suppress a check on another feed.
        let client = Source::default();
        Self {
            tx,
            rx,
            prefs,
            system,
            frontend: frontend::Frontend::default(),
            shortcut: shortcut::State::default(),
            banana: banana::State::default(),
            client,
            writable,
            armada,
            warmup: true,
            rebind: Default::default(),
            routes_changed: false,
            last_receipt: now,
            next_auto: now + Duration::from_secs(12),
            next_job: armada.then_some(now),
            polling: false,
            submitting: false,
            work_epoch: 0,
            expected,
            handoff: Default::default(),
            unresolved: invalid,
            external: false,
            reboot_check: Default::default(),
            armada_service: os::Service::default(),
            job: None,
            job_error: if invalid {
                jobs::UNKNOWN.into()
            } else {
                String::new()
            },
            missed_boot: None,
            observation: Default::default(),
            steam_status: Default::default(),
            phase: None,
            restart: None,
        }
    }
    pub fn armada_locked(&self) -> bool {
        self.unresolved || self.expected.is_some() || !matches!(self.handoff, jobs::Handoff::None)
    }
    pub fn armada_supported(&self) -> bool {
        self.armada
    }

    pub fn attach_frontend(&mut self, paths: &Paths) {
        self.banana
            .attach(paths, self.writable, self.prefs.last_banana);
        self.frontend
            .attach(paths, self.writable, self.prefs.last_frontend);
    }
    pub fn candidate(&self) -> Option<&os::Candidate> {
        if !self.armada {
            return None;
        }
        self.prefs
            .system
            .as_ref()
            .filter(|c| c.key == self.system.key)
            .map(|c| &c.result)
    }
    pub fn latest(&self) -> Option<u64> {
        if self.client.key.is_empty() {
            return None;
        }
        self.prefs
            .client
            .as_ref()
            .filter(|c| c.key == self.client.key)
            .map(|c| c.result)
    }
    pub fn last(&self, system: bool) -> Option<i64> {
        if system {
            if !self.armada {
                return None;
            }
            self.prefs
                .system
                .as_ref()
                .filter(|c| c.key == self.system.key)
                .map(|c| c.at)
        } else {
            self.prefs
                .client
                .as_ref()
                .filter(|c| c.key == self.client.key)
                .map(|c| c.at)
        }
    }
    pub fn schedule(&self) -> Schedule {
        self.prefs.schedule
    }
    pub fn unverified_deployment(&self) -> bool {
        if !self.armada {
            return false;
        }
        if self.armada_locked() {
            return true;
        }
        let Some(local) = self.system.local.as_ref() else {
            return self.prefs.deployment.is_some();
        };
        if local.pending.is_some() || local.rollback {
            return local.reboot_target().is_none_or(|target| {
                self.prefs
                    .deployment
                    .as_deref()
                    .is_some_and(|t| t != target)
            });
        }
        self.prefs
            .deployment
            .as_ref()
            .is_some_and(|target| local.digest != *target && local.checksum != *target)
    }
    fn offer_setup(&mut self) -> bool {
        if !self.writable || !self.armada || !self.prefs.notify || self.prefs.setup_offered {
            return false;
        }
        let Some(status) = self.frontend.status.as_ref() else {
            return false;
        };
        if status.active.as_ref() != Some(&status.selected)
            || status.prepared.is_some()
            || !status
                .maintenance
                .as_ref()
                .is_some_and(frontend::Maintenance::setup)
        {
            return false;
        }
        self.prefs.setup_offered = true;
        true
    }

    pub fn notify(&self) -> bool {
        self.prefs.notify
    }
    pub fn option(&mut self, db: &rusqlite::Connection, key: &str, value: &str) -> Result<()> {
        let old = (self.prefs.notify, self.prefs.schedule);
        match key {
            "notify" => self.prefs.notify = value == "true",
            "frequency" => {
                if let Some(s) = value
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| Schedule::ALL.get(i))
                {
                    self.prefs.schedule = *s;
                }
            }
            _ => return Ok(()),
        }
        if let Err(e) = db::set(db, "update_center", &self.prefs) {
            (self.prefs.notify, self.prefs.schedule) = old;
            return Err(e);
        }
        Ok(())
    }
    fn spawn(&self, task: impl FnOnce() -> Reply + Send + 'static) -> bool {
        let tx = self.tx.clone();
        thread::Builder::new()
            .name("update-query".into())
            .spawn(move || {
                let _ = tx.send(task());
            })
            .is_ok()
    }
    pub fn active(&self) -> bool {
        self.armada
            && (self.external
                || self.submitting
                || (self.expected.is_some() && !self.unresolved)
                || self.job.as_ref().is_some_and(|j| j.state == "running"))
    }
    pub fn prevent_sleep(&self) -> bool {
        self.active()
            || self.shortcut.writing()
            || self.frontend.writing()
            || self.banana.writing()
            || self.restart.is_some()
            || self.steam_updating()
    }
    pub(crate) fn steam_updating(&self) -> bool {
        matches!(
            self.phase,
            Some(Phase::Downloading(_) | Phase::Installing | Phase::Verifying | Phase::Restarting)
        )
    }
    pub fn system_busy(&self) -> bool {
        self.frontend.writing()
            || self.shortcut.writing()
            || self.banana.writing()
            || self.active()
            || (self.armada && self.system.busy())
    }
    fn work_key(&self) -> String {
        format!("{SYSTEM}:{}", self.work_epoch)
    }

    pub(super) fn work_card(&self) -> Option<Card> {
        let subtitle = self.system_status()?;
        Some(Card {
            id: self.work_key(),
            title: "Armada 系统更新".into(),
            subtitle,
            ..Default::default()
        })
    }

    pub(super) fn work_target(&self, id: &str) -> Option<Destination> {
        (self.active() && id == self.work_key()).then_some(Destination::Work(self.work_epoch))
    }

    pub(super) fn current_target(&self, target: Destination) -> bool {
        match target {
            Destination::Armada => self.armada_supported(),
            Destination::Work(epoch) => self.active() && self.work_epoch == epoch,
            _ => true,
        }
    }

    pub fn system_status(&self) -> Option<String> {
        if !self.armada {
            return None;
        }
        if self.external {
            return Some("外部系统更新进行中".into());
        }
        if self.submitting {
            return Some("正在提交".into());
        }
        if self.active() {
            if !self.job_error.is_empty() {
                return Some("正在核实更新状态".into());
            }
            if self.expected.is_none() {
                return Some(self.job.as_ref().and_then(|j| j.progress).map_or_else(
                    || "外部系统更新进行中".into(),
                    |p| format!("外部系统更新 · {p}%"),
                ));
            }
            return Some(match self.job.as_ref() {
                Some(j) if j.state == "running" => match j.action.as_str() {
                    "channel" => "正在切换通道".into(),
                    "rollback" => "正在准备回退".into(),
                    _ => j.progress.map_or("正在准备更新".into(), |p| {
                        format!("正在下载并安装 · {p}%")
                    }),
                },
                _ if self.expected.as_ref().is_some_and(|p| p.acknowledged) => {
                    "系统更新请求已受理".into()
                }
                _ => "正在核实更新请求".into(),
            });
        }
        None
    }

    pub fn system_progress(&self) -> Option<Progress> {
        if self.active() && !self.submitting && self.job_error.is_empty() {
            if let Some(job) = self
                .job
                .as_ref()
                .filter(|j| j.state == "running" && j.action == "install")
            {
                return Some(job.progress.map_or_else(
                    || {
                        if self.expected.is_some() {
                            "正在准备系统更新".into()
                        } else {
                            "外部系统更新进行中".into()
                        }
                    },
                    |n| {
                        Progress::measured(
                            if self.expected.is_some() {
                                "正在下载并安装"
                            } else {
                                "外部系统更新"
                            },
                            u64::from(n),
                            100,
                        )
                    },
                ));
            }
        }
        self.system_status()
            .map(Progress::from)
            .or_else(|| self.system.checking().then(|| "正在检查更新".into()))
    }

    pub fn steam_progress(&self) -> Option<Progress> {
        if self.restart.is_some() {
            return Some("正在重启 Steam".into());
        }
        match self.phase {
            Some(Phase::Downloading(Some(n))) => {
                Some(Progress::measured("正在下载", u64::from(n), 100))
            }
            Some(Phase::Downloading(None)) => Some("正在下载".into()),
            Some(Phase::Installing) => Some("正在安装".into()),
            Some(Phase::Verifying) => Some("正在校验安装".into()),
            Some(Phase::Checking) => Some("Steam 正在检查更新".into()),
            Some(Phase::Restarting) => Some("正在启动 Steam".into()),
            _ => self.client.checking().then(|| "正在检查更新".into()),
        }
    }
    pub fn os_probe(&mut self, req: Request) {
        if !self.armada || self.active() || !self.system.begin(req) {
            return;
        }
        self.next_job = Some(Instant::now());
        let generation = self.system.generation;
        if !self.spawn(move || {
            let service = os::service();
            Reply::System(
                generation,
                service,
                Box::new(probe(
                    || {
                        os::deployment().map(|mut l| {
                            l.helper = service;
                            l
                        })
                    },
                    || route(Scope::Armada),
                    system_key,
                    req,
                    |local, route| (os::check(local, route), None),
                )),
            )
        }) {
            self.system.pending = None;
            self.system.error = "无法启动检查".into()
        }
    }
    pub fn set_network_epoch(&mut self, epoch: Arc<AtomicU64>, wdeck: Arc<AtomicU64>) {
        self.system.epoch = epoch.clone();
        self.client.epoch = epoch;
        self.banana.network_epoch = wdeck.clone();
        self.frontend.set_network_epoch(wdeck);
    }

    fn refresh_cached_routes(&mut self) {
        self.rebind.revision = self.rebind.revision.wrapping_add(1);
        if self.rebind.pending {
            return;
        }
        let system = self
            .system
            .local
            .as_ref()
            .filter(|_| {
                self.armada
                    && self.prefs.system.is_some()
                    && self.system.key.is_empty()
                    && !self.system.busy()
            })
            .map(|local| (self.system.generation, system_key(local)));
        let client = self
            .client
            .local
            .as_ref()
            .filter(|_| {
                self.prefs.client.is_some() && self.client.key.is_empty() && !self.client.busy()
            })
            .map(|local| (self.client.generation, client_key(local)));
        if system.is_none() && client.is_none() {
            return;
        }
        let revision = self.rebind.revision;
        let epoch = self.system.epoch.load(Ordering::Acquire);
        self.rebind.pending = self.spawn(move || {
            let key = |scope, (generation, source): (u64, String)| {
                route(scope)
                    .ok()
                    .map(|r| (generation, identity(&source, &r)))
            };
            Reply::Keys(Keys {
                revision,
                epoch,
                system: system.and_then(|s| key(Scope::Armada, s)),
                client: client.and_then(|s| key(Scope::Steam, s)),
            })
        });
    }

    fn restore_keys(&mut self, keys: Keys) {
        self.rebind.pending = false;
        if keys.revision != self.rebind.revision
            || keys.epoch != self.system.epoch.load(Ordering::Acquire)
        {
            self.refresh_cached_routes();
            return;
        }
        if self.system.error.is_empty() {
            self.system
                .restore_key(keys.system, self.prefs.system.as_ref());
        }
        self.client
            .restore_key(keys.client, self.prefs.client.as_ref());
    }

    pub fn network_changed(&mut self) {
        self.routes_changed = true;
        self.frontend.network_changed();
        self.banana.network_changed();
    }
    pub fn invalidate(&mut self, system: bool, client: bool) {
        if self.armada && system {
            self.system.invalidate();
        }
        if client {
            self.client.invalidate();
        }
        if system || client {
            self.routes_changed = true;
            self.refresh_cached_routes();
        }
    }
    pub(crate) fn proposal_current(&self, proposal: &Proposal) -> bool {
        if !self.writable
            || self.system_busy()
            || self.system.local.as_ref() != Some(&proposal.local)
            || self.armada_locked()
            || !proposal.local.helper.ready()
            || proposal.local.pending.is_some()
            || proposal.local.rollback
        {
            return false;
        }
        match &proposal.action {
            os::Action::Install(candidate) => {
                !proposal.key.is_empty()
                    && self.system.key == proposal.key
                    && self.system.error.is_empty()
                    && candidate.available
                    && candidate.enough_space != Some(false)
                    && self.candidate() == Some(candidate)
            }
            os::Action::Channel(_) | os::Action::Rollback => true,
        }
    }

    pub fn submit(&mut self, db: &rusqlite::Connection, proposal: Proposal) {
        if !self.armada {
            return;
        }
        if !self.proposal_current(&proposal) {
            self.job_error = "系统状态已变化，请重新检查".into();
            return;
        }
        self.job_error.clear();
        let Ok(pending) = jobs::Pending::new(&proposal) else {
            self.job_error = "无法核实当前部署，请重新检查".into();
            return;
        };
        if !self.record(db, Some(pending.clone())) {
            return;
        }
        let operation = pending.operation;
        self.job = None;
        self.work_epoch = self.work_epoch.wrapping_add(1);
        let work_epoch = self.work_epoch;
        let epoch = self.system.epoch.clone();
        let started = epoch.load(Ordering::Acquire);
        self.submitting = self.spawn(move || {
            Reply::Accepted(
                work_epoch,
                (|| {
                    update_guard::armada_check().map_err(|e| run::reason(e).to_owned())?;
                    let online = matches!(proposal.action, os::Action::Install(_));
                    let r = if online {
                        route(Scope::Armada)?
                    } else {
                        NetworkRoute::default()
                    };
                    let local = os::local()?;
                    if local != proposal.local
                        || (online && identity(&system_key(&local), &r) != proposal.key)
                    {
                        return Err("更新目标或代理已变化，请重新检查".into());
                    }
                    if online && epoch.load(Ordering::Acquire) != started {
                        return Err("网络已变化，请重新检查更新".into());
                    }
                    os::submit(&local, &proposal.action, &r, &operation)
                })(),
            )
        });
        if !self.submitting {
            self.record(db, None);
            self.job_error = "无法提交系统更新".into()
        }
    }
    fn auto(&mut self, home: &std::path::Path) {
        let now = db::now();
        let sched = self.schedule();
        self.banana.automatic(sched);
        self.frontend.auto(sched);
        if self.armada
            && sched.due(
                self.last(true)
                    .unwrap_or_default()
                    .max(self.system.last_attempt),
                now,
                !self.system.checked_this_boot,
            )
        {
            self.os_probe(Request::Automatic)
        }
        if (wdeck_launcher::gamescope_x86() || self.steam_status == steam::Status::Verified)
            && sched.due(
                self.last(false)
                    .unwrap_or_default()
                    .max(self.client.last_attempt),
                now,
                !self.client.checked_this_boot,
            )
        {
            self.client_probe(home, Request::Automatic)
        }
    }
    fn maintain(&mut self, home: &std::path::Path) {
        let now = Instant::now();
        if self.writable && now >= self.next_auto {
            if self.warmup {
                self.warmup = false;
                if self.armada
                    && (self.prefs.deployment.is_some() || self.schedule() != Schedule::Off)
                {
                    self.os_probe(Request::Local);
                }
                if self.schedule() != Schedule::Off {
                    self.client_probe(home, Request::Local);
                }
                self.next_auto = now + Duration::from_secs(35);
            } else {
                self.next_auto = now + Duration::from_secs(300);
                self.auto(home);
            }
        }
        if self.armada
            && self.writable
            && !self.submitting
            && !self.polling
            && self.next_job.is_some_and(|t| now >= t)
        {
            let resuming = !self.active() || self.job.is_none();
            let verify = !resuming && self.last_receipt.elapsed() > Duration::from_secs(15);
            if verify {
                self.last_receipt = now;
            }
            self.next_job = Some(now + Duration::from_secs(3));
            let work_epoch = self.work_epoch;
            let expected = self.expected.clone();
            let reconcile = self.handoff.due(now);
            self.polling = self.spawn(move || {
                let (job, activity) =
                    jobs::observe(expected.as_ref(), verify || resuming, reconcile);
                Reply::Job(work_epoch, job, activity)
            });
        }
        if self.restart.as_ref().is_some_and(|(t, _)| *t <= now) {
            self.restart = None;
        }
    }
}

impl Core {
    pub(super) fn update_notice(&mut self, system: bool, body: &str) {
        if system && !self.updater.armada_supported() {
            return;
        }
        self.banner(Toast {
            id: if system { SYSTEM } else { CLIENT }.into(),
            title: if system {
                "Armada 系统"
            } else {
                "Steam 客户端"
            }
            .into(),
            body: body.into(),
            ..Default::default()
        });
    }
    pub(super) fn open_updates(&mut self, target: Destination) -> Result<()> {
        if !self.updater.current_target(target) {
            return Ok(());
        }
        self.open_management(
            ManagementKind::Updates,
            None,
            Some(View::UpdateTarget(target)),
        )
    }

    pub(super) fn frontend_available(&self) -> bool {
        self.monitor.seat.accepts_input()
            && !self.update_conflict()
            && self.control.power_exit.is_none()
            && !self.switching.exclusive()
            && self.pending_player.is_empty()
            && self.launching.is_none()
            && self.monitor.launch_intent.is_none()
            && self.control.leaving.is_none()
            && !self.control.idle.sleep_in_progress(Instant::now())
            && !self.updater.steam_updating()
    }
    fn poll_frontend(&mut self, render: &mut bool) -> Result<()> {
        if !self.updater.frontend.busy() {
            return Ok(());
        }
        let allow = if self.updater.frontend.activating() {
            self.monitor.sequence > 0
                && self.monitor.seat.accepts_input()
                && (!self.managed || self.monitor.controls_ready())
                && self.control.leaving.is_none()
        } else {
            self.updater.frontend.writing()
                && self.frontend_available()
                && (self.updater.frontend.installing() || self.tasks.groups.is_empty())
        };
        let writing = self.updater.frontend.writing();
        let pending = self.frontend_pending().is_some();
        while let Some(change) = self.updater.frontend.poll(allow) {
            *render |= match self.pages.view(UPDATES) {
                Some(View::Updates(
                    Screen::Frontend
                    | Screen::Hub
                    | Screen::Components
                    | Screen::Maintenance
                    | Screen::FrontendAdvanced
                    | Screen::FrontendNotes,
                )) => true,
                _ => writing != self.updater.frontend.writing(),
            };
            if change.checked {
                self.updater.prefs.last_frontend = self.updater.frontend.last;
                if db::set(&self.db, "update_center", &self.updater.prefs).is_err() {
                    self.inform("更新检查记录未能保存");
                }
            }
            if let Some(ok) = change.activation {
                self.finish_core_activation(ok)?;
            }
            if self.updater.offer_setup() {
                if db::set(&self.db, "update_center", &self.updater.prefs).is_err() {
                    self.inform("未能保存系统组件提示状态");
                }
                self.banner(Toast {
                    id: SETUP.into(),
                    title: "系统组件".into(),
                    body: "可在更新中心查看如何完成设置。".into(),
                    ..Default::default()
                });
            }
            if change.installed && self.offer_installed_switch()? {
                if self.notices.retire_task(FRONTEND) {
                    self.update_notices()?;
                }
                continue;
            }
            if let Some(message) = change.message {
                if !change.checked || self.updater.notify() {
                    let continuing = self
                        .updater
                        .frontend
                        .offer(false)
                        .is_some_and(|p| p.action == frontend::Action::Continue);
                    if let Some(toast) = self.notices.push_workflow(Toast {
                        id: FRONTEND.into(),
                        title: if continuing {
                            "继续更新 wDeck"
                        } else {
                            "wDeck 更新"
                        }
                        .into(),
                        body: message,
                        ..Default::default()
                    }) {
                        self.toast(toast);
                        self.update_notices()?;
                    }
                }
            }
        }
        if pending != self.frontend_pending().is_some() {
            self.refresh_startup_page()?;
        }
        Ok(())
    }
    pub(super) fn update_tick(&mut self) -> Result<()> {
        // Invalidating an offer may produce no worker reply. Revoke the old
        // page permit even when there are no cached routes to rebind.
        let mut render = std::mem::take(&mut self.updater.routes_changed);
        while let Ok(reply) = self.updater.rx.try_recv() {
            let mut save = false;
            let mut notice = None;
            let mut proxy = None;
            let u = &mut self.updater;
            if !u.armada_supported()
                && matches!(
                    &reply,
                    Reply::System(..) | Reply::Accepted(_, _) | Reply::Job(..)
                )
            {
                continue;
            }
            match reply {
                Reply::Shortcut(state) => {
                    let writing = u.shortcut.writing();
                    u.shortcut = state;
                    self.refresh_shortcut_warning()?;
                    if writing {
                        self.inform(if state == shortcut::State::Installed {
                            "已核实 Plasma 桌面入口"
                        } else {
                            "未能确认桌面入口，请在组件详情中重新检查"
                        });
                    }
                }
                Reply::Keys(keys) => u.restore_keys(keys),
                Reply::System(generation, service, r) => {
                    let old = u.candidate().map(|c| c.digest.clone());
                    let local = u.system.pending == Some(Request::Local);
                    match u.system.accept(generation, &mut u.prefs.system, *r) {
                        ProbeResult::Ignore => continue,
                        ProbeResult::Retry(req) => {
                            u.os_probe(req);
                            render = true;
                            continue;
                        }
                        ProbeResult::Applied { save: checked, .. } => save = checked,
                    }
                    u.armada_service = service;
                    if local {
                        u.refresh_cached_routes();
                    }
                    let checking = u.expected.is_some();
                    save |= u.review_deployment(&mut notice);
                    if checking && u.expected.is_none() {
                        // The authoritative result may have come from the ID
                        // archive while status.json already belongs to someone else.
                        u.next_job = Some(Instant::now());
                        if !u.record(&self.db, None) {
                            notice = Some((true, u.job_error.clone()));
                        }
                        save = false;
                    }
                    if save
                        && u.notify()
                        && u.system.local.as_ref().is_some_and(|l| l.pending.is_none())
                        && notice.is_none()
                    {
                        if let Some(c) = u
                            .candidate()
                            .filter(|c| c.available && Some(&c.digest) != old.as_ref())
                        {
                            notice = Some((true, format!("可更新至 {}", c.version)));
                        }
                    }
                }
                Reply::Steam(generation, inspection) => {
                    let client::Inspection {
                        status,
                        restart,
                        report: r,
                        completed,
                    } = *inspection;
                    let old = u.latest();
                    let old_source = u.client.local.as_ref().map(client_key);

                    let local = u.client.pending == Some(Request::Local);
                    match u.client.accept(generation, &mut u.prefs.client, r) {
                        ProbeResult::Ignore => continue,
                        ProbeResult::Retry(req) => {
                            u.client_probe(&self.paths.home, req);
                            render = true;
                            continue;
                        }
                        ProbeResult::Applied {
                            save: checked,
                            proxy: evidence,
                        } => {
                            save = checked;
                            proxy = evidence;
                        }
                    }
                    u.steam_status = status;
                    if !local && status != steam::Status::Verified {
                        // This operation never compared the active feed.
                        u.client.last_attempt = 0;
                        u.client.checked_this_boot = false;
                    }
                    let pending = restart.is_some() && u.observation.restart != restart;
                    u.observation.restart = restart;
                    if local {
                        // Re-entry can race an out-of-process route change.
                        // Never show the old check before its route is rebound.
                        u.client.key.clear();
                        u.refresh_cached_routes();
                    }
                    if let Some(version) = completed {
                        u.observation.expected = None;
                        if u.notify() {
                            notice = Some((false, format!("Steam 已更新至 {version}")));
                        }
                    } else if u.notify() && pending {
                        notice = Some((false, "Steam 已下载更新，可在空闲时重启客户端".into()));
                    } else if save && u.notify() && u.phase != Some(Phase::Pending) {
                        if let Some(version) = u.latest().filter(|v| {
                            (Some(*v) != old
                                || u.client.local.as_ref().map(client_key) != old_source)
                                && u.client.local.as_ref().is_some_and(|l| l.version < *v)
                        }) {
                            notice = Some((false, format!("可更新至 {version}")));
                        }
                    }
                }
                Reply::Accepted(epoch, result) => {
                    if epoch != u.work_epoch || !u.submitting {
                        continue;
                    }
                    u.submitting = false;
                    u.last_receipt = Instant::now();
                    u.next_job = Some(Instant::now());
                    match result {
                        Ok(receipt) => {
                            u.prefs.system = None;
                            u.missed_boot = None;
                            if receipt == os::Receipt::Unconfirmed {
                                u.job_error = jobs::UNKNOWN.into();
                                notice = Some((true, u.job_error.clone()));
                                save = true;
                            } else if let Some(pending) = &mut u.expected {
                                pending.acknowledged = true;
                                // A failed acknowledgment write must not retire the
                                // original intent or stop tracking the active worker.
                                if !db::save_preference(&self.db, jobs::JOURNAL, &u.expected)
                                    .unwrap_or(false)
                                {
                                    u.job_error = jobs::UNKNOWN.into();
                                }
                                save = true;
                            }
                        }
                        Err(error) => {
                            u.job_error = error;
                            u.record(&self.db, None);
                            notice = Some((true, u.job_error.clone()));
                            u.os_probe(Request::Local)
                        }
                    }
                    self.cards();
                }
                Reply::Job(epoch, result, activity) => {
                    let owned = u.expected.is_some();
                    match u.observe_job(epoch, result, activity) {
                        jobs::Change::None => continue,
                        jobs::Change::Progress => {}
                        jobs::Change::Finished { message, refresh } => {
                            save = true;
                            if owned && u.expected.is_none() {
                                u.record(&self.db, None);
                                save = false;
                            }
                            if !message.is_empty() {
                                notice = Some((true, message));
                            }
                            u.os_probe(refresh);
                        }
                    }
                    self.cards();
                }
                Reply::Log(generation, event) => {
                    if !u.observe_steam(generation, event, &self.paths.home) {
                        continue;
                    }
                }
            }
            if save && db::set(&self.db, "update_center", &self.updater.prefs).is_err() {
                self.inform("更新检查记录未能保存")
            }
            if let Some((system, text)) = notice {
                self.update_notice(system, &text)
            }
            if let Some((endpoint, connected)) = proxy {
                self.proxy_evidence(&endpoint, connected)?;
            }
            render = true;
        }
        self.poll_frontend(&mut render)?;
        render |= self.poll_banana()?;
        if self.control.leaving.is_none()
            && self.control.power_exit.is_none()
            && !self.switching.exclusive()
        {
            self.updater.maintain(&self.paths.home);
        }
        if render
            && matches!(
                self.pages.view(UPDATES),
                Some(View::Updates(
                    Screen::Hub
                        | Screen::Steam
                        | Screen::RestartSteam(_)
                        | Screen::Armada
                        | Screen::Frontend
                        | Screen::Components
                        | Screen::Maintenance
                        | Screen::FrontendNotes
                        | Screen::Banana(..)
                        | Screen::ArmadaAdvanced
                        | Screen::FrontendAdvanced
                        | Screen::BananaAdvanced
                        | Screen::Confirm(_)
                        | Screen::Reboot(_)
                ))
            )
        {
            self.render_page(UPDATES)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{local_client, native_fixture};
