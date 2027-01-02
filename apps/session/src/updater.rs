//! Update workers report facts only. Authorization, UI and SQLite stay with the session.
use super::*;
pub(super) mod banana;
pub(super) mod frontend;
mod jobs;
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
    Shortcut(shortcut::State),
    SwitchCore,
    Advanced,
    ArmadaAdvanced,
    FrontendAdvanced,
    BananaAdvanced,
    Preferences,
    Confirm(Box<Proposal>),
    RestartSteam,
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
            && self.error.is_empty()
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
    format!("{}|{}", l.channel, l.version)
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
    System(u64, Box<Report<os::Local, os::Candidate>>),
    Steam(u64, Report<steam::Local, u64>),
    Accepted(Result<String, String>, Option<String>),
    Job(u64, Result<Option<os::Job>, String>, bool),
    Log(u64, Option<Phase>),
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
    last_receipt: Instant,
    next_auto: Instant,
    next_job: Option<Instant>,
    polling: bool,
    submitting: bool,
    work_epoch: u64,
    expected: Option<String>,
    pub job: Option<os::Job>,
    pub job_error: String,
    watch: Option<Sender<()>>,
    watch_generation: u64,
    pub phase: Option<Phase>,
    pub restart: Option<Instant>,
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
        let system = Source {
            last_attempt: prefs.system.as_ref().map_or(0, |c| c.at),
            ..Source::default()
        };
        let client = Source {
            last_attempt: prefs.client.as_ref().map_or(0, |c| c.at),
            ..Source::default()
        };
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
            last_receipt: now,
            next_auto: now + Duration::from_secs(12),
            next_job: armada.then_some(now),
            polling: false,
            submitting: false,
            work_epoch: 0,
            expected: None,
            job: None,
            job_error: String::new(),
            watch: None,
            watch_generation: 0,
            phase: None,
            restart: None,
        }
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
        self.armada
            && self.prefs.deployment.as_ref().is_some_and(|target| {
                self.system.local.as_ref().is_none_or(|local| {
                    if local.pending.is_some() || local.rollback {
                        local.pending_digest.as_ref() != Some(target)
                    } else {
                        &local.digest != target
                    }
                })
            })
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
            && (self.submitting
                || self.expected.is_some()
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
        if self.submitting {
            return Some("正在提交".into());
        }
        if self.active() {
            if !self.job_error.is_empty() {
                return Some("正在核实更新状态".into());
            }
            return Some(match self.job.as_ref() {
                Some(j) if j.state == "running" => match j.action.as_str() {
                    "channel" => "正在切换通道".into(),
                    "rollback" => "正在准备回退".into(),
                    _ => j.progress.map_or("正在准备更新".into(), |p| {
                        format!("正在下载并安装 · {p}%")
                    }),
                },
                _ => "正在启动更新".into(),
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
                    || "正在准备系统更新".into(),
                    |n| Progress::measured("正在下载并安装", u64::from(n), 100),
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
            Reply::System(
                generation,
                Box::new(probe(
                    os::local,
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
    pub fn client_probe(&mut self, home: &std::path::Path, req: Request) {
        if !self.client.begin(req) {
            return;
        }
        if req == Request::Check && self.phase == Some(Phase::Failed) {
            self.phase = None;
        }
        let home = home.to_owned();
        let generation = self.client.generation;
        if !self.spawn(move || {
            Reply::Steam(
                generation,
                probe(
                    || steam::local(&home),
                    || route(Scope::Steam),
                    client_key,
                    req,
                    steam::check_observed,
                ),
            )
        }) {
            self.client.pending = None;
            self.client.error = "无法启动检查".into()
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
        self.system
            .restore_key(keys.system, self.prefs.system.as_ref());
        self.client
            .restore_key(keys.client, self.prefs.client.as_ref());
    }

    pub fn network_changed(&mut self) {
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
            self.refresh_cached_routes();
        }
    }
    fn proposal_current(&self, proposal: &Proposal) -> bool {
        if !self.writable
            || self.system_busy()
            || self.system.local.as_ref() != Some(&proposal.local)
            || !proposal.local.helper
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

    pub fn submit(&mut self, proposal: Proposal) {
        if !self.armada {
            return;
        }
        if !self.proposal_current(&proposal) {
            self.job_error = "系统状态已变化，请重新检查".into();
            return;
        }
        self.job_error.clear();
        let target = match &proposal.action {
            os::Action::Install(c) => Some(c.digest.clone()),
            _ => None,
        };
        let epoch = self.system.epoch.clone();
        let started = epoch.load(Ordering::Acquire);
        self.submitting = self.spawn(move || {
            Reply::Accepted(
                (|| {
                    update_guard::check().map_err(|e| run::reason(e).to_owned())?;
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
                    os::submit(&local, &proposal.action, &r)
                })(),
                target,
            )
        });
        if self.submitting {
            self.work_epoch += 1;
        } else {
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
        if sched.due(
            self.last(false)
                .unwrap_or_default()
                .max(self.client.last_attempt),
            now,
            !self.client.checked_this_boot,
        ) {
            self.client_probe(home, Request::Automatic)
        }
    }
    pub fn stop_watching(&mut self) {
        self.watch = None;
        self.watch_generation = self.watch_generation.wrapping_add(1);
        if self.client.busy() {
            self.client.invalidate();
        }
        self.phase = None;
    }
    pub fn watch_steam(&mut self, home: &std::path::Path) {
        if self.watch.is_some() {
            return;
        }
        self.stop_watching();
        let generation = self.watch_generation;
        let home = home.to_owned();
        let tx = self.tx.clone();
        // A single bounded observer per managed client. Dropping the sender
        // on exit/restart interrupts the wait and retires all queued log hints.
        let (stop, rx) = bounded::<()>(0);
        if thread::Builder::new()
            .name("steam-update-log".into())
            .spawn(move || {
                let mut watch = steam::Watch::start(&home);
                let mut last = Instant::now();
                while matches!(
                    rx.recv_timeout(Duration::from_secs(2)),
                    Err(crossbeam_channel::RecvTimeoutError::Timeout)
                ) {
                    if let Some(phase) = watch.poll() {
                        last = Instant::now();
                        if tx.send(Reply::Log(generation, Some(phase))).is_err() {
                            return;
                        }
                        if matches!(phase, Phase::Failed | Phase::Ready) {
                            break;
                        }
                    } else if last.elapsed() > Duration::from_secs(300) {
                        break;
                    }
                }
                let _ = tx.send(Reply::Log(generation, None));
            })
            .is_ok()
        {
            self.watch = Some(stop);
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
            let resuming = !self.active();
            let verify = !resuming && self.last_receipt.elapsed() > Duration::from_secs(15);
            if verify {
                self.last_receipt = now;
            }
            self.next_job = Some(now + Duration::from_secs(3));
            let work_epoch = self.work_epoch;
            self.polling = self.spawn(move || {
                let result = os::job();
                let orphan = resuming && matches!(&result,Ok(Some(job)) if job.state=="running");
                let stopped = (verify || orphan)
                    && matches!(os::worker_active(), Ok(false))
                    && update_guard::vendor_idle().is_ok();
                Reply::Job(work_epoch, result, stopped)
            });
        }
        if self.restart.is_some_and(|t| t <= now) {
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
        let mut render = false;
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
                Reply::System(generation, r) => {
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
                    if local {
                        u.refresh_cached_routes();
                    }
                    if !u.active() {
                        if let (Some(target), Some(l)) = (&u.prefs.deployment, &u.system.local) {
                            if l.pending.is_none() {
                                if &l.digest == target {
                                    notice = Some((true, format!("已启动 Armada {}", l.current)));
                                } else if u.job_error.is_empty() {
                                    u.job_error = "未启动预期的更新版本，请核对系统部署".into();
                                }
                                u.prefs.deployment = None;
                                save = true;
                            } else if l.pending_digest.as_ref() != Some(target) {
                                u.job_error = "待重启版本与预期不符，请在 Armada 工具中核对".into();
                            }
                        }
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
                Reply::Steam(generation, r) => {
                    let old = u.latest();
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
                    if local {
                        u.refresh_cached_routes();
                    }
                    if save && u.notify() {
                        if let Some(version) = u.latest().filter(|v| {
                            Some(*v) != old
                                && u.client.local.as_ref().is_some_and(|l| l.version < *v)
                        }) {
                            notice = Some((false, format!("可更新至 {version}")));
                        }
                    }
                }
                Reply::Accepted(result, target) => {
                    u.submitting = false;
                    u.next_job = Some(Instant::now());
                    match result {
                        Ok(id) => {
                            u.last_receipt = Instant::now();
                            u.expected = Some(id);
                            u.job = None;
                            u.prefs.system = None;
                            u.prefs.deployment = target;
                            save = true;
                        }
                        Err(e) => {
                            notice = Some((true, e.clone()));
                            u.job_error = e;
                            u.os_probe(Request::Local)
                        }
                    }
                    self.cards();
                }
                Reply::Job(epoch, result, stopped) => {
                    match u.observe_job(epoch, result, stopped) {
                        jobs::Change::None => continue,
                        jobs::Change::Progress => {}
                        jobs::Change::Finished { message, refresh } => {
                            save = true;
                            notice = Some((true, message));
                            u.os_probe(refresh);
                        }
                    }
                    self.cards();
                }
                Reply::Log(generation, phase) => {
                    if generation != u.watch_generation {
                        continue;
                    }
                    let Some(phase) = phase else {
                        u.watch = None;
                        if !matches!(u.phase, Some(Phase::Failed | Phase::Pending | Phase::Ready)) {
                            u.phase = None;
                            u.client_probe(&self.paths.home, Request::Local);
                        }
                        continue;
                    };
                    if u.phase == Some(phase) {
                        continue;
                    }
                    u.phase = Some(phase);
                    if matches!(phase, Phase::Ready | Phase::Failed | Phase::Restarting) {
                        if u.client.busy() {
                            u.client.invalidate();
                        }
                        u.client_probe(&self.paths.home, Request::Local);
                    }
                    if phase == Phase::Pending {
                        notice = Some((false, "更新已下载，请重启 Steam".into()))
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
                        | Screen::Armada
                        | Screen::Frontend
                        | Screen::Components
                        | Screen::FrontendNotes
                        | Screen::Banana(..)
                        | Screen::ArmadaAdvanced
                        | Screen::FrontendAdvanced
                        | Screen::BananaAdvanced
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
