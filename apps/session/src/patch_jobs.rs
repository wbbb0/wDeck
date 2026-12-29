//! Session owns admission, conflict reservations and durable publication receipts.
//! The bounded worker owns all filesystem work, including dropping staged data.
mod journal;
#[cfg(test)]
mod tests;
mod worker;
#[cfg(test)]
pub(crate) use tests::patch_fixture;

use crate::{db, file_requests::Check, Core};
use anyhow::{ensure, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_launcher::{SteamPatchTarget, SteamRoot};
use wdeck_storage::{
    lexical_overlap,
    patch::{Counts, Folder, Index, MemberId, Preview, StageIdentity, Target},
    patch_archive::Archive,
    Cancellation, RootIdentity, SessionPassword,
};

const CAPACITY: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) struct Checked {
    game: Game,
    evidence: SteamPatchTarget,
    origin: RootIdentity,
}

impl Checked {
    pub(crate) fn install(&self) -> Uuid {
        self.game.install
    }
    pub(crate) fn path(&self) -> &Path {
        &self.game.path
    }
    pub(crate) fn origin(&self) -> &RootIdentity {
        &self.origin
    }
}

pub(crate) struct Source {
    path: PathBuf,
    data: Input,
}

enum Input {
    Folder(Folder),
    Archive(Box<Archive>, Option<Arc<SessionPassword>>),
}

impl Source {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    /// Additional input space needed while extracting an archive.
    pub(crate) fn input_bytes(&self) -> u64 {
        match &self.data {
            Input::Folder(_) => 0,
            Input::Archive(archive, _) => archive.input_bytes(),
        }
    }
    fn retained_bytes(&self) -> usize {
        self.path.capacity()
            + match &self.data {
                Input::Folder(folder) => folder.index().retained_bytes(),
                Input::Archive(archive, _) => archive.retained_bytes(),
            }
    }

    pub(crate) fn index(&self) -> &Index {
        match &self.data {
            Input::Folder(folder) => folder.index(),
            Input::Archive(archive, _) => archive.index(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Plan {
    pub target: Arc<Checked>,
    pub source: Arc<Source>,
    pub parent: Option<MemberId>,
    pub ids: Vec<MemberId>,
    pub subdirectory: Option<(PathBuf, RootIdentity)>,
}
impl Plan {
    fn destination(&self) -> Target<'_> {
        Target {
            game: self.target.path(),
            origin: self.target.origin(),
            subdirectory: self.subdirectory.as_ref().map(|(p, id)| (p.as_path(), id)),
        }
    }
}

pub(crate) enum Event {
    Checked(Uuid, Result<Arc<Checked>>),
    Scanned(Uuid, Result<Arc<Source>>),
    Previewed(Uuid, Result<Arc<Preview>>),
    Finished(Uuid, Outcome),
}

pub(crate) struct Outcome {
    pub install: Uuid,
    pub done: Option<Counts>,
    pub result: Result<()>,
    pub review: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Game {
    install: Uuid,
    app: String,
    path: PathBuf,
    steam: SteamRoot,
    client: Option<wdeck_launcher::SteamClientLease>,
}

#[derive(Clone, Eq, PartialEq)]
struct Scope {
    data: PathBuf,
    saves: PathBuf,
    // Every protected path belongs to exactly one set. Check shared
    // claims for source and game together, including their physical aliases.
    source: Vec<PathBuf>,
    common: Vec<PathBuf>,
}

enum Work {
    Check(Game),
    Scan(Check, Option<Arc<SessionPassword>>),
    Preview(Plan),
    Install(Plan, Arc<Preview>),
}

struct Request {
    id: Uuid,
    work: Work,
    scope: Arc<Scope>,
    cancel: Cancellation,
}

enum Reply {
    Ready(Uuid, StageIdentity, Sender<bool>),
    Complete(Uuid, Event),
}

#[derive(Clone, Copy)]
enum Kind {
    Check,
    Scan,
    Preview,
    Install,
}

struct Pending {
    kind: Kind,
    cancel: Cancellation,
    since: Instant,
}

struct Write {
    id: Uuid,
    target: Arc<Checked>,
    scope: Arc<Scope>,
    marked: bool,
    row_hint: usize,
}

pub(crate) struct Jobs {
    tx: Sender<Request>,
    rx: Receiver<Reply>,
    pending: HashMap<Uuid, Pending>,
    write: Option<Write>,
    journal: journal::Journal,
}

impl Jobs {
    pub(crate) fn open(db: &rusqlite::Connection) -> Result<Self> {
        let journal = journal::Journal::load(db)?;
        let (tx, requests) = bounded(CAPACITY);
        let (reports, rx) = bounded(CAPACITY + 1);
        std::thread::Builder::new()
            .name("patch-io".into())
            .spawn(move || worker::run(requests, reports))?;
        Ok(Self {
            tx,
            rx,
            pending: HashMap::new(),
            write: None,
            journal,
        })
    }

    pub(crate) fn cancel(&self, id: Uuid) {
        if let Some(job) = self.pending.get(&id) {
            job.cancel.cancel();
        }
    }
    pub(crate) fn busy(&self) -> bool {
        self.write.is_some()
    }
    pub(crate) fn has_work(&self) -> bool {
        !self.pending.is_empty()
    }
    pub(crate) fn running(&self, install: Uuid) -> Option<Uuid> {
        self.write
            .as_ref()
            .filter(|w| w.target.install() == install)
            .map(|w| w.id)
    }
    pub(crate) fn conflicts(&self, app: &str, path: &Path) -> bool {
        self.write
            .as_ref()
            .is_some_and(|w| w.target.game.app == app || lexical_overlap(path, w.target.path()))
    }
    /// Includes moved or uninstalled games. A pending publication is not a review.
    pub(crate) fn reviews(&self) -> impl Iterator<Item = (Uuid, &str, &Path)> + '_ {
        let active = self.write.as_ref().map(|w| w.id);
        self.journal
            .reviews()
            .filter(move |(id, _, _)| Some(*id) != active)
    }

    pub(crate) fn review(&self, install: Uuid) -> Option<Uuid> {
        self.journal
            .review(install)
            .filter(|id| self.running(install) != Some(*id))
    }

    fn authorize(&mut self, db: &rusqlite::Connection, id: Uuid, stage: StageIdentity) -> bool {
        self.pending
            .get(&id)
            .is_some_and(|p| !p.cancel.is_cancelled())
            && self.write.as_mut().is_some_and(|w| {
                if w.id != id || w.marked {
                    return false;
                }
                w.marked = self.journal.begin(db, id, &w.target, stage).is_ok();
                w.marked
            })
    }

    fn settle(&mut self, db: &rusqlite::Connection, id: Uuid, mut event: Event) -> Option<Event> {
        let job = self.pending.remove(&id)?;
        if let Event::Finished(_, outcome) = &mut event {
            let w = self.write.take()?;
            if w.marked && !outcome.review && self.journal.finish(db, id).is_err() {
                outcome.review = true;
                outcome.result = Err(anyhow::anyhow!("安装记录未能结算，请核实游戏文件"));
            }
        } else if job.cancel.is_cancelled() {
            let error = anyhow::anyhow!("已取消补丁检查");
            event = match job.kind {
                Kind::Check => Event::Checked(id, Err(error)),
                Kind::Scan => Event::Scanned(id, Err(error)),
                Kind::Preview => Event::Previewed(id, Err(error)),
                Kind::Install => unreachable!(),
            };
        }
        Some(event)
    }

    fn send(&mut self, work: Work, scope: Scope) -> Result<Uuid> {
        ensure!(
            self.pending.len() < CAPACITY && !self.busy(),
            "补丁任务正忙，请稍后重试"
        );
        let scope = Arc::new(scope);
        let id = Uuid::new_v4();
        let cancel = Cancellation::default();
        let kind = match &work {
            Work::Check(_) => Kind::Check,
            Work::Scan(..) => Kind::Scan,
            Work::Preview(_) => Kind::Preview,
            Work::Install(plan, _) => {
                self.journal.admit(&plan.target)?;
                Kind::Install
            }
        };
        let write = if let Work::Install(plan, _) = &work {
            Some(Write {
                id,
                target: plan.target.clone(),
                scope: scope.clone(),
                marked: false,
                row_hint: 0,
            })
        } else {
            None
        };
        self.tx
            .try_send(Request {
                id,
                work,
                scope,
                cancel: cancel.clone(),
            })
            .map_err(|_| anyhow::anyhow!("补丁工作线程不可用"))?;
        self.write = write;
        self.pending.insert(
            id,
            Pending {
                kind,
                cancel,
                since: Instant::now(),
            },
        );
        Ok(id)
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        for job in self.pending.values() {
            job.cancel.cancel();
        }
    }
}

impl Core {
    pub(crate) fn patch_check(&mut self, install: Uuid) -> Result<Uuid> {
        let game = self.patch_game(install)?;
        let scope = self.patch_scope(Some(&game));
        self.patch_jobs.send(Work::Check(game), scope)
    }

    pub(crate) fn patch_scan(
        &mut self,
        check: Check,
        password: Option<Arc<SessionPassword>>,
    ) -> Result<Uuid> {
        ensure!(!check.remote, "补丁来源必须在本地");
        let scope = self.patch_scope(None);
        self.patch_jobs.send(Work::Scan(check, password), scope)
    }

    pub(crate) fn patch_preview(&mut self, plan: Plan) -> Result<Uuid> {
        let scope = self.patch_plan_scope(&plan)?;
        self.patch_jobs.send(Work::Preview(plan), scope)
    }

    pub(crate) fn patch_submit(&mut self, plan: Plan, approved: Arc<Preview>) -> Result<Uuid> {
        let scope = self.patch_plan_scope(&plan)?;
        ensure!(self.admit_task(), "当前不能开始安装补丁");
        self.patch_jobs.send(Work::Install(plan, approved), scope)
    }

    fn patch_plan_scope(&self, plan: &Plan) -> Result<Scope> {
        ensure!(
            self.patch_game(plan.target.install())? == plan.target.game,
            "游戏安装已变化"
        );
        Ok(self.patch_scope(Some(&plan.target.game)))
    }

    fn patch_game(&self, install: Uuid) -> Result<Game> {
        let row = self
            .games
            .iter()
            .find(|row| row.install.id == install)
            .context("游戏已移除")?;
        self.check_patch_candidate(row)?;
        let steam = self
            .monitor
            .catalog
            .steam_root
            .clone()
            .context("请重新扫描 Steam 游戏库")?;
        Ok(Game {
            install,
            app: row.steam.clone().context("仅支持 Steam 游戏")?,
            path: row.install.root.clone(),
            steam,
            client: self.tasks.steam_lease.clone(),
        })
    }

    /// Cheap per-row filter only. The worker authorizes the actual installation.
    pub(crate) fn check_patch_candidate(&self, row: &db::Record) -> Result<()> {
        let install = row.install.id;
        let app = row.steam.as_deref().context("仅支持 Steam 游戏")?;
        ensure!(
            db::steam_id(app) == Some(install)
                && !row.hidden
                && row.available
                && row.install.runner == wdeck_protocol::Runner::Steam
                && self.monitor.catalog.ready(row),
            "请重新检查 Steam 游戏安装"
        );
        let id = row.id();
        ensure!(
            !self.tasks.present(&id)
                && !self.tasks.steam_games.contains(&id)
                && !self.pending_launch.contains_key(&id)
                && !self.dispatched.contains(&id)
                && !self.monitor.game_launches.contains_key(&id)
                && self.launching.as_ref() != Some(&id)
                && !self.preparing_game(install)
                && !self.run.steam_starting
                && !self.steam_list.writing()
                && !self.steam_install_pending()
                && !self.pending_launch.contains_key("steam")
                && !self.tasks.local_census_lost
                && !self.activity.closing("steam")
                && self.updater.restart.is_none()
                && (if self.tasks.present("steam") {
                    self.tasks.steam_census_current
                        && self.tasks.steam_ready
                        && self.tasks.steam_lease.as_ref().is_some_and(|lease| {
                            Some(&lease.root) == self.monitor.catalog.steam_root.as_ref()
                        })
                } else {
                    self.tasks.steam_lease.is_none() && !self.tasks.steam_ready
                })
                && self.tasks.unassigned_steam.is_empty(),
            "请先退出游戏并等待 Steam 完成操作"
        );
        ensure!(
            !self.disk.blocks(install)
                && !self.transfers.busy()
                && !self.transfers.blocks(install)
                && !self.repairing(install)
                && !self.pending_player.contains_key(&id)
                && !self.archives.busy_for_repair(install)
                && !self.workflow.editing(&install)
                && !self.workflow.reserves_install(&row.install)
                && !self.updater.prevent_sleep()
                && !self.updater.frontend.writing(),
            "游戏有冲突任务"
        );
        ensure!(
            !self.files_tasks.busy() && self.monitor.catalog.steam_root.is_some(),
            "请等待文件任务或库检查完成"
        );
        ensure!(
            self.patch_jobs.review(install).is_none(),
            "请先核实上次补丁安装结果"
        );
        Ok(())
    }

    fn patch_scope(&self, game: Option<&Game>) -> Scope {
        let mut source = self.file_protected(None);
        let mut target = Vec::new();
        if let Some(game) = game {
            // Exempt only this installation and the registered Steam containers
            // that own it. Re-add independent claims even at identical paths.
            let standard = self.paths.home.join(".local/share/Steam");
            let compatibility = self.paths.home.join(".steam");
            target.extend(
                source
                    .iter()
                    .filter(|p| {
                        **p != game.path
                            && !(game.path.starts_with(p)
                                && (**p == standard
                                    || **p == compatibility
                                    || p.as_path() == game.steam.path()
                                    || self.steam_roots.contains(p)))
                    })
                    .cloned(),
            );
            target.extend([self.paths.data.clone(), self.paths.runtime.clone()]);
            target.extend(
                self.games
                    .iter()
                    .filter(|r| r.install.id != game.install)
                    .map(|r| r.install.root.clone()),
            );
            target.extend(self.files_tasks.claims());
            target.extend(self.transfers.claims());
            target.sort_unstable();
            target.dedup();
            source.retain(|p| target.binary_search(p).is_err());
        }
        Scope {
            data: self.paths.data.clone(),
            saves: self.paths.saves.clone(),
            source,
            common: target,
        }
    }

    /// Actor loop calls this even when the original page or client is gone.
    pub(crate) fn poll_patch_jobs(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        let jobs = &self.patch_jobs;
        for job in jobs.pending.values() {
            if !matches!(job.kind, Kind::Install) && job.since.elapsed() > TIMEOUT {
                job.cancel.cancel();
            }
        }
        if let Some(w) = &jobs.write {
            // A cached slot avoids a full catalogue search on every tick.
            // It is only a hint. Match the installation UUID and all evidence.
            let game = &w.target.game;
            let row = self
                .games
                .get(w.row_hint)
                .filter(|row| row.install.id == game.install)
                .map(|row| (w.row_hint, row))
                .or_else(|| {
                    self.games
                        .iter()
                        .enumerate()
                        .find(|(_, row)| row.install.id == game.install)
                });
            match row {
                Some((index, row))
                    if row.steam.as_ref() == Some(&game.app)
                        && row.install.root == game.path
                        && self.monitor.catalog.steam_root.as_ref() == Some(&game.steam)
                        && self.tasks.steam_lease == game.client
                        && self.check_patch_candidate(row).is_ok() =>
                {
                    self.patch_jobs
                        .write
                        .as_mut()
                        .expect("reserved installation")
                        .row_hint = index;
                }
                _ => jobs.cancel(w.id),
            }
        }
        while let Some((id, install)) = self.patch_jobs.journal.recovered() {
            events.push(Event::Finished(
                id,
                Outcome {
                    install,
                    done: None,
                    result: Err(anyhow::anyhow!("上次安装中断，请通过 Steam 核实游戏文件")),
                    review: true,
                },
            ));
        }
        loop {
            let reply = match self.patch_jobs.rx.try_recv() {
                Ok(reply) => reply,
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    let jobs = &mut self.patch_jobs;
                    for (id, pending) in jobs.pending.drain() {
                        let error = anyhow::anyhow!("补丁工作线程已退出");
                        events.push(match pending.kind {
                            Kind::Check => Event::Checked(id, Err(error)),
                            Kind::Scan => Event::Scanned(id, Err(error)),
                            Kind::Preview => Event::Previewed(id, Err(error)),
                            Kind::Install => {
                                let w = jobs.write.take().expect("reserved installation");
                                Event::Finished(
                                    id,
                                    Outcome {
                                        install: w.target.install(),
                                        done: None,
                                        result: Err(error),
                                        review: w.marked,
                                    },
                                )
                            }
                        });
                    }
                    break;
                }
            };
            match reply {
                Reply::Ready(id, stage, permit) => {
                    let allowed = self.patch_jobs.write.as_ref().is_some_and(|w| {
                        w.id == id
                            && !w.marked
                            && self.patch_game(w.target.install()).as_ref().ok()
                                == Some(&w.target.game)
                            && self.patch_scope(Some(&w.target.game)) == *w.scope
                    });
                    let accepted = allowed && self.patch_jobs.authorize(&self.db, id, stage);
                    let _ = permit.try_send(accepted);
                }
                Reply::Complete(id, event) => {
                    let Some(mut event) = self.patch_jobs.settle(&self.db, id, event) else {
                        continue;
                    };
                    if let Event::Checked(_, Ok(target)) = &event {
                        if self.patch_game(target.install()).as_ref().ok() != Some(&target.game) {
                            event = Event::Checked(id, Err(anyhow::anyhow!("游戏状态已变化")));
                        }
                    }
                    events.push(event);
                }
            }
        }
        events
    }

    /// Explicit user acknowledgement only. Never clean a path from a receipt.
    pub(crate) fn acknowledge_patch_review(&mut self, id: Uuid) -> Result<()> {
        ensure!(!self.patch_jobs.busy(), "安装尚未结算");
        self.patch_jobs.journal.finish(&self.db, id)
    }
}
