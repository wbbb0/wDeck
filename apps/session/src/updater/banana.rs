//! One global runner installation. The event loop owns permissions, while one
//! worker stages a release or game and waits for a short final commit grant.
mod cache;
mod install;
mod job;
mod release;
mod slots;
#[cfg(test)]
mod tests;
mod tools;

use super::{route, Progress, Schedule, Scope, Screen};
use crate::{
    db::{self, Paths, Record},
    pages::{View, UPDATES},
    Core,
};
use cache::Receipt;
use crossbeam_channel::{bounded, Receiver, Sender, TryRecvError};
use install::{Build, Selection};
use job::{Job, CANCELLED, CHANGED};
use release::Release;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};
use uuid::Uuid;
use wdeck_protocol::{
    GameAction, ManagementKind, PlatformId, Role, Runner, RunnerReadiness as Ready, Toast,
};
use wdeck_workflow::Installation;

type Result<T> = std::result::Result<T, &'static str>;
const PROXY: &str = "无法读取 wDeck 代理，请在网络代理设置中重新选择";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Proposal {
    current: Option<Release>,
    pub target: Release,
    pub rollback: bool,
    pub repair: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Prepare {
    pub install: Uuid,
    pub play: bool,
    epoch: u64,
    view: Uuid,
    title: u64,
    position: u64,
    digest: String,
}

impl Prepare {
    fn matches(&self, g: &Installation, b: &Build) -> bool {
        self.install == g.id
            && g.native_id == Some(self.title)
            && self.position == g.position_version
            && self.digest == b.release.digest
            && b.supports(self.title)
            && g.runner == Runner::Emulated(PlatformId::Switch2)
    }
}

/// Cloned before queueing Start::Game and retained through process tracking
/// and post-exit save discovery. Expiring a launch card never releases this lease.
pub(crate) struct Ticket {
    build: Box<Build>,
    ready: Arc<ReadyPack>,
    _lease: Arc<()>,
}
impl Ticket {
    pub fn runner(&self, paths: &Paths, record: &Record) -> Result<wdeck_launcher::Runner> {
        let game = cache::launch(paths, record, &self.build, &self.ready.receipt)
            .inspect_err(|_| self.ready.invalid.store(true, Ordering::Release))?;
        Ok(wdeck_launcher::Runner::BananaNative(Box::new(game)))
    }
}

struct ReadyPack {
    receipt: Receipt,
    invalid: AtomicBool,
}
impl From<Receipt> for ReadyPack {
    fn from(receipt: Receipt) -> Self {
        Self {
            receipt,
            invalid: AtomicBool::new(false),
        }
    }
}

enum Kind {
    Local,
    Check { automatic: bool },
    Switch,
    Prepare(Prepare),
}

enum Completed {
    Local(Box<Selection>, bool, bool, Option<HashMap<Uuid, Receipt>>),
    Checked(Result<Release>),
    Switched(Box<Selection>, bool),
    Prepared(Receipt),
}

enum Event {
    Progress(Progress),
    Commit(Sender<Result<()>>),
    Done(Result<Completed>),
}

struct Task {
    kind: Kind,
    events: Receiver<Event>,
    cancel: Arc<AtomicBool>,
    permit: Option<Sender<Result<()>>>,
    committed: bool,
    check_after_local: bool,
}
impl Drop for Task {
    fn drop(&mut self) {
        if !self.committed {
            self.cancel.store(true, Ordering::Release);
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    data: Option<PathBuf>,
    selection: Selection,
    tools_ready: bool,
    lease: Arc<()>,
    ready: HashMap<Uuid, Arc<ReadyPack>>,
    task: Option<Task>,
    latest: Option<Result<Release>>,
    pub progress: Progress,
    pub message: String,
    pub generation: u64,
    pub last: i64,
    attempted: i64,
    pub(super) network_epoch: Arc<std::sync::atomic::AtomicU64>,
    check_epoch: Option<u64>,
    broken: bool,
    pub damaged: bool,
}

fn request_route(fixed: Option<&wdeck_proxy::Route>) -> Result<wdeck_proxy::Route> {
    fixed
        .cloned()
        .map_or_else(|| route(Scope::Wdeck).map_err(|_| PROXY), Ok)
}

impl State {
    pub(super) fn network_changed(&mut self) {
        self.check_epoch = None;
        if self.latest.take().is_some() {
            self.message.clear();
        }
    }
    fn current_route(&self) -> bool {
        self.check_epoch == Some(self.network_epoch.load(Ordering::Acquire))
    }
    fn check_message(&self) -> &'static str {
        match &self.latest {
            Some(Err(error)) => error,
            Some(Ok(release)) if self.current() != Some(release) => {
                "发现可用的 Banana Native 社区构建"
            }
            Some(Ok(_)) if self.damaged => "请重新安装当前构建或回退上一版",
            Some(Ok(_)) => "已是最新版本",
            None => "",
        }
    }
    pub fn attach(&mut self, paths: &Paths, writable: bool, last: i64) {
        self.last = last;
        if !cfg!(target_arch = "aarch64") || !writable {
            return;
        }
        self.data = Some(paths.data.clone());
        self.load();
    }

    fn load(&mut self) {
        self.begin(Kind::Local, "正在核验本机运行器", |job, data| {
            let (local, damaged) = install::local(&data, &job)?;
            let ready = cache::load(&data);
            let tools = !damaged && tools::ready(&job, &data, &local);
            Ok(Completed::Local(
                Box::new(local),
                damaged,
                tools,
                Some(ready),
            ))
        });
    }

    pub(super) fn inspect(&mut self) {
        self.begin(Kind::Local, "正在核验本机运行器", |job, data| {
            let (local, damaged) = install::inspect(&data, &job)?;
            let tools = !damaged && tools::ready(&job, &data, &local);
            Ok(Completed::Local(Box::new(local), damaged, tools, None))
        });
    }

    pub fn available(&self) -> bool {
        self.supported() && !self.broken
    }
    pub fn supported(&self) -> bool {
        self.data.is_some()
    }
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }
    pub fn checking(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|t| matches!(t.kind, Kind::Check { .. }) || t.check_after_local)
    }
    pub fn writing(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|t| matches!(t.kind, Kind::Switch | Kind::Prepare(_)))
    }
    fn occupied(&self) -> bool {
        Arc::strong_count(&self.lease) > 1
    }
    pub fn cancellable(&self) -> bool {
        self.task.as_ref().is_some_and(|t| {
            !matches!(t.kind, Kind::Local) && !t.committed && !t.cancel.load(Ordering::Acquire)
        })
    }
    pub fn cancel(&mut self) {
        if self.cancellable() {
            self.task
                .as_ref()
                .unwrap()
                .cancel
                .store(true, Ordering::Release);
            self.progress = "正在取消".into();
        }
    }
    pub fn current(&self) -> Option<&Release> {
        self.selection.current()
    }
    pub fn hosts(&self) -> usize {
        self.selection.active.as_ref().map_or(0, |a| a.hosts.len())
    }

    fn readiness(&self, g: &Installation) -> Ready {
        if !self.available() || self.damaged {
            return Ready::Unavailable;
        }
        if self.task.as_ref().is_some_and(|t| {
            matches!(t.kind, Kind::Local | Kind::Prepare(_)) || t.permit.is_some() || t.committed
        }) {
            return Ready::Busy;
        }
        let Some(build) = self.selection.active.as_ref() else {
            return if self.writing() {
                Ready::Busy
            } else {
                Ready::Install
            };
        };
        if !g.native_id.is_some_and(|id| build.supports(id)) {
            return Ready::Unsupported;
        }
        if self.tools_ready
            && self
                .ready
                .get(&g.id)
                .is_some_and(|r| !r.invalid.load(Ordering::Acquire) && r.receipt.matches(g, build))
        {
            return Ready::Ready;
        }
        if self.busy() {
            return Ready::Busy;
        }
        Ready::Prepare
    }

    fn begin(
        &mut self,
        kind: Kind,
        text: &str,
        run: impl FnOnce(Job, PathBuf) -> Result<Completed> + Send + 'static,
    ) {
        let Some(data) = self.data.clone().filter(|_| !self.busy()) else {
            return;
        };
        if matches!(kind, Kind::Check { .. }) {
            self.check_epoch = Some(self.network_epoch.load(Ordering::Acquire));
            self.latest = None;
        }
        let (tx, events) = bounded(8);
        let cancel = Arc::new(AtomicBool::new(false));
        let job = Job {
            events: tx.clone(),
            cancelled: cancel.clone(),
        };
        if std::thread::Builder::new()
            .name("banana".into())
            .spawn(move || {
                let _ = tx.send(Event::Done(run(job, data)));
            })
            .is_err()
        {
            self.message = "运行器任务启动失败".into();
            return;
        }
        self.message.clear();
        self.progress = text.into();
        self.generation = self.generation.wrapping_add(1).max(1);
        self.task = Some(Task {
            kind,
            events,
            cancel,
            permit: None,
            committed: false,
            check_after_local: false,
        });
    }

    pub fn check(&mut self, automatic: bool) {
        if !self.supported() {
            return;
        }
        if self.broken && !self.busy() && !automatic {
            self.inspect();
        }
        if let Some(task) = self.task.as_mut() {
            if !automatic && matches!(task.kind, Kind::Local) {
                task.check_after_local = true;
            }
            return;
        }
        if self.broken {
            return;
        }
        self.attempted = db::now();
        let current = self.current().cloned();
        self.begin(
            Kind::Check { automatic },
            "正在检查社区发布",
            move |job, data| {
                let found =
                    request_route(None).and_then(|route| release::latest(&job, Some(&route)));
                job.check()?;
                install::ensure_current(&data, current.as_ref())?;
                Ok(Completed::Checked(found.and_then(|release| {
                    release.newer(current.as_ref())?;
                    Ok(release)
                })))
            },
        );
    }

    pub fn automatic(&mut self, schedule: Schedule) {
        if self.current().is_some()
            && schedule.due(
                self.last.max(self.attempted),
                db::now(),
                self.attempted == 0,
            )
        {
            self.check(true);
        }
    }

    pub fn offer(&self, rollback: bool) -> Option<Proposal> {
        if !self.available() || self.busy() {
            return None;
        }
        let target = if rollback {
            &self.selection.previous.as_ref()?.release
        } else {
            self.latest.as_ref()?.as_ref().ok().filter(|r| {
                self.current_route()
                    && (r.newer(self.current()) == Ok(true)
                        || self.damaged && self.current() == Some(*r))
            })?
        };
        Some(Proposal {
            current: self.current().cloned(),
            target: target.clone(),
            rollback,
            repair: self.damaged,
        })
    }

    pub fn submit(&mut self, p: &Proposal) {
        if self.offer(p.rollback).as_ref() != Some(p) {
            self.message = CHANGED.into();
            return;
        }
        let p = p.clone();
        self.begin(
            Kind::Switch,
            "正在核验目标版本",
            move |job, data| {
                let selection = install::switch(&data, &job, &p, None)?;
                let tools = tools::ready(&job, &data, &selection);
                Ok(Completed::Switched(Box::new(selection), tools))
            },
        );
    }
}

impl Core {
    pub(crate) fn runner_readiness(&self, r: &Record) -> Option<Ready> {
        match r.install.runner {
            Runner::Emulated(PlatformId::Switch2) => {
                Some(self.updater.banana.readiness(&r.install))
            }
            _ => None,
        }
    }

    pub(crate) fn runner_ticket(&self, r: &Record) -> anyhow::Result<Option<Ticket>> {
        let Some(state) = self.runner_readiness(r) else {
            return Ok(None);
        };
        anyhow::ensure!(state == Ready::Ready, "runner not ready");
        let b = &self.updater.banana;
        Ok(Some(Ticket {
            build: Box::new(b.selection.active.clone().expect("ready runner")),
            ready: b.ready[&r.install.id].clone(),
            _lease: b.lease.clone(),
        }))
    }

    pub(crate) fn preparing_game(&self, install: Uuid) -> bool {
        matches!(self.updater.banana.task.as_ref().map(|t| &t.kind),
            Some(Kind::Prepare(p)) if p.install == install)
    }

    pub(crate) fn open_runner(&mut self, r: &Record, play: bool) -> anyhow::Result<()> {
        let Some(state) = self.runner_readiness(r) else {
            return Ok(());
        };
        self.open_updates(super::Destination::Runner {
            install: r.install.id,
            position: r.install.position_version,
            readiness: state,
            play,
        })
    }

    pub(crate) fn confirm_banana(
        &mut self,
        r: &Record,
        view: Uuid,
        play: bool,
    ) -> anyhow::Result<()> {
        if self.runner_readiness(r) != Some(Ready::Prepare) {
            return Ok(());
        }
        if self.updater.banana.occupied() {
            self.inform("准备需要较多内存，请先退出正在运行的 Banana 游戏");
            return Ok(());
        }
        let plan = Prepare {
            install: r.install.id,
            play,
            epoch: self.focus.epoch,
            view,
            title: r.install.native_id.expect("supported title"),
            position: r.install.position_version,
            digest: self
                .updater
                .banana
                .current()
                .expect("installed")
                .digest
                .clone(),
        };
        self.push(
            UPDATES,
            View::Updates(Screen::BananaPrepare(Box::new(plan))),
        )
    }

    fn preparable(&self, p: &Prepare) -> Option<Installation> {
        let b = &self.updater.banana;
        let r = self.game(&p.install.to_string()).ok()?;
        let g = &r.install;
        if !p.matches(g, b.selection.active.as_ref()?)
            || !r.available
            || r.hidden
            || self.disk.blocks(g.id)
            || self.transfers.blocks(g.id)
            || self.repairing(g.id)
            || self.workflow.reserves_install(g)
            || self.tasks.present(&r.id())
            || self.pending_launch.contains_key(&r.id())
            || self.pending_player.contains_key(&r.id())
            || b.occupied()
        {
            return None;
        }
        Some(r.install)
    }

    pub(crate) fn submit_banana(&mut self, p: &Prepare) {
        let Some(game) = self
            .preparable(p)
            .filter(|_| !self.updater.banana.busy() && self.accepts_page_reply(UPDATES, p.epoch))
        else {
            self.inform("运行状态或文件已变化，请重新选择准备");
            return;
        };
        let b = &mut self.updater.banana;
        let build = b.selection.active.clone().expect("validated runner");
        let epoch = b.network_epoch.clone();
        b.begin(
            Kind::Prepare(p.clone()),
            "正在核验游戏文件",
            move |job, data| {
                let prepared = cache::prepare(&data, &game, &build, &job, None, &epoch)?;
                Ok(Completed::Prepared(prepared))
            },
        );
        self.library();
    }

    /// No process or I/O on the session thread. Check the same view, installation,
    /// focus generation and runtime both before publication and before autoplay.
    pub(super) fn poll_banana(&mut self) -> anyhow::Result<bool> {
        let Some(mut task) = self.updater.banana.task.take() else {
            return Ok(false);
        };
        let mut redraw = false;
        let mut refresh = false;
        let finished = loop {
            match task.events.try_recv() {
                Ok(Event::Progress(progress)) => {
                    if !task.cancel.load(Ordering::Acquire) {
                        self.updater.banana.progress = progress;
                        redraw = true;
                    }
                }
                Ok(Event::Commit(tx)) => {
                    task.permit = Some(tx);
                    self.updater.banana.progress = "已准备好，退出 Banana 游戏后自动切换".into();
                    refresh = true;
                }
                Ok(Event::Done(result)) => break Some(result),
                Err(TryRecvError::Empty) => break None,
                Err(TryRecvError::Disconnected) => break Some(Err("运行器任务已中断")),
            }
        };
        if let Some(mut result) = finished {
            if !task.committed && task.cancel.load(Ordering::Acquire) {
                result = Err(CANCELLED);
            }
            let mut launch = None;
            let mut notice = !matches!(task.kind, Kind::Local | Kind::Check { .. });
            let mut check_again = false;
            let mut reload = false;
            let b = &mut self.updater.banana;
            if !b.current_route() && matches!(task.kind, Kind::Check { .. }) {
                result = Err("网络已变化，请重新检查运行器更新");
            }
            let message = match result {
                Ok(Completed::Local(selection, damaged, tools, ready)) => {
                    if b.selection != *selection || !b.current_route() {
                        b.latest = None;
                    }
                    b.selection = *selection;
                    b.tools_ready = tools;
                    b.damaged = damaged;
                    if let Some(ready) = ready {
                        b.ready = ready
                            .into_iter()
                            .map(|(id, r)| (id, Arc::new(r.into())))
                            .collect();
                    }
                    b.broken = false;
                    check_again = task.check_after_local;
                    b.check_message()
                }
                Ok(Completed::Checked(result)) => {
                    if let Ok(release) = &result {
                        b.last = db::now();
                        self.updater.prefs.last_banana = b.last;
                        let _ = db::set(&self.db, "update_center", &self.updater.prefs);
                        notice = b.current() != Some(release)
                            && self.updater.prefs.notify
                            && matches!(task.kind, Kind::Check { automatic: true });
                    }
                    b.latest = Some(result);
                    b.check_message()
                }
                Ok(Completed::Switched(selection, tools)) => {
                    b.latest = None;
                    b.selection = *selection;
                    b.tools_ready = tools;
                    b.damaged = false;
                    "运行器切换完成"
                }
                Ok(Completed::Prepared(receipt)) => {
                    b.tools_ready = true;
                    b.ready.insert(receipt.install, Arc::new(receipt.into()));
                    if let Kind::Prepare(p) = &task.kind {
                        if p.play
                            && self.pages.view(UPDATES)
                                == Some(View::Updates(Screen::Banana(Some(p.install), p.view)))
                        {
                            launch = Some((p.install.to_string(), p.epoch));
                        }
                    }
                    "游戏准备完成"
                }
                Err(error) => {
                    if matches!(task.kind, Kind::Local)
                        || matches!(task.kind, Kind::Check { .. }) && error == CHANGED
                    {
                        b.broken = true;
                        b.latest = None;
                    } else if matches!(task.kind, Kind::Switch) {
                        check_again = error == CHANGED;
                        reload = task.committed || check_again;
                    }
                    error
                }
            };
            b.progress = Progress::default();
            if reload {
                b.latest = None;
                b.load();
            }
            if check_again {
                b.check(false);
            }
            b.message = message.into();
            self.library();
            if let Some((id, _)) =
                launch.filter(|(_, epoch)| self.accepts_page_reply(UPDATES, *epoch))
            {
                self.pop(UPDATES)?;
                self.game_action(&id, GameAction::Play)?;
                return Ok(false);
            }
            if notice {
                self.banner(Toast {
                    id: super::BANANA.into(),
                    title: "Banana Native".into(),
                    body: message.into(),
                    ..Default::default()
                });
            }
            for role in [Role::Home, Role::App(ManagementKind::Game)] {
                if matches!(self.pages.view(role), Some(View::Game(id, _) | View::GameMenu(id))
                    if self.games.iter().any(|game| game.id() == id))
                {
                    self.render_page(role)?;
                }
            }
            return Ok(true);
        }

        let cancelled = task.cancel.load(Ordering::Acquire);
        if task.permit.is_some() && (cancelled || !self.updater.banana.occupied()) {
            let permit = task.permit.take().unwrap();
            let valid = !self.updater.frontend.writing()
                && !self.updater.active()
                && self.control.leaving.is_none()
                && !self.control.idle.sleep_in_progress(Instant::now())
                && match &task.kind {
                    Kind::Prepare(p) => self.preparable(p).is_some(),
                    Kind::Switch => true,
                    _ => false,
                };
            let grant = if cancelled {
                Err(CANCELLED)
            } else if valid {
                Ok(())
            } else {
                Err(CHANGED)
            };
            task.committed = grant.is_ok();
            let _ = permit.send(grant);
            self.updater.banana.progress = "正在完成任务".into();
            redraw = true;
        }
        self.updater.banana.task = Some(task);
        if refresh {
            self.library();
        }
        Ok(refresh
            || redraw
                && matches!(
                    self.pages.view(UPDATES),
                    Some(View::Updates(Screen::Hub | Screen::Banana(..)))
                ))
    }
}
