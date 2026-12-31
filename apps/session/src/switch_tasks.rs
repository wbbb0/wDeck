//! A confirmed switch owns a fixed list of process/window instances. Runtime
//! observations can settle that list, but cannot extend its authority.
pub(crate) mod power;
#[cfg(test)]
mod tests;

use crate::{library::CloseRequest, run::Start, scene::PowerSeat, Core};
use anyhow::{ensure, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender, TryRecvError};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_launcher::{ProcessIdentity, SteamClientLease};
use wdeck_protocol::TaskClose;

const CHANGED: &str = "待关闭的应用或关闭权限已变化，请重新确认";
const NO_SEAT: &str = "会话已失去座席或关闭许可";
const BUSY: &str = "关闭任务队列繁忙";
const TIMEOUT: &str = "应用未在限时内退出或完成存档检查";
const THAW_TIMEOUT: &str = "游戏未能及时解除暂停";
const SAVE_PROMPT: &str = "应用需要确认保存，请在该应用中处理";
const WINDOW_FAILED: &str = "关闭窗口的请求未送达";
const CHECK_TIMEOUT: Duration = Duration::from_secs(12);
const GAME_TIMEOUT: Duration = Duration::from_secs(75);
const WINDOW_TIMEOUT: Duration = Duration::from_secs(15);
const THAW_LIMIT: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Entry {
    pub task: String,
    pub title: String,
    pub action: TaskClose,
    pub detail: &'static str,
    proof: Proof,
    nested: Option<Uuid>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Proof {
    Local(Uuid),
    SteamGame {
        lease: SteamClientLease,
        app: u32,
        run: Option<Uuid>,
        members: Vec<ProcessIdentity>,
    },
    SteamClient(SteamClientLease),
}

impl Entry {
    fn same_target(&self, other: &Self) -> bool {
        if self.task != other.task || self.action != other.action || self.nested != other.nested {
            return false;
        }
        match (&self.proof, &other.proof) {
            (
                Proof::SteamGame {
                    lease, app, run, ..
                },
                Proof::SteamGame {
                    lease: other_lease,
                    app: other_app,
                    run: other_run,
                    ..
                },
            ) => lease == other_lease && app == other_app && run == other_run,
            _ => self.proof == other.proof,
        }
    }

    fn window(&self) -> Option<u32> {
        match self.action {
            TaskClose::Window { window, .. } => Some(window),
            _ => None,
        }
    }

    fn close_request(&self) -> Option<CloseRequest> {
        let TaskClose::Window {
            life,
            window,
            pid,
            start_time,
        } = self.action
        else {
            return None;
        };
        Some(match self.nested {
            Some(run) => CloseRequest::Nested {
                task: self.task.clone(),
                run,
            },
            None => CloseRequest::Window {
                life,
                task: self.task.clone(),
                window,
                pid,
                start_time,
            },
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Plan {
    pub entries: Vec<Entry>,
    pub blockers: Vec<String>,
}

pub(super) struct Probe {
    pub system_exit: bool,
    pub local: BTreeMap<String, Uuid>,
    pub steam: Option<SteamClientLease>,
    pub steam_games: Vec<(u32, Vec<ProcessIdentity>)>,
}

impl From<&Plan> for Probe {
    fn from(plan: &Plan) -> Self {
        let mut probe = Self {
            system_exit: false,
            local: BTreeMap::new(),
            steam: None,
            steam_games: vec![],
        };
        for entry in &plan.entries {
            match &entry.proof {
                Proof::Local(run) => {
                    probe.local.insert(entry.task.clone(), *run);
                }
                Proof::SteamGame { app, members, .. } => {
                    probe.steam_games.push((*app, members.clone()));
                }
                Proof::SteamClient(lease) => probe.steam = Some(lease.clone()),
            }
        }
        probe
    }
}

#[derive(Clone)]
pub(super) struct Permit {
    allowed: Arc<AtomicBool>,
    seat: PowerSeat,
    pub steam: Option<SteamClientLease>,
}

impl Permit {
    fn revoke(&self) {
        self.allowed.store(false, Ordering::Release);
    }

    pub(super) fn current(&self) -> bool {
        self.allowed.load(Ordering::Acquire) && self.seat.current()
    }

    /// Must run off the session and input loops. The final token check also
    /// handles a cancel or focus change received during the seat query.
    pub(super) fn active(&self) -> bool {
        self.current()
            && std::env::var("WDECK_SESSION_ID")
                .ok()
                .and_then(|id| wdeck_device::Device::for_session(id).ok())
                .is_some_and(|device| {
                    device.active_for(|| self.seat.still_active() && self.current())
                })
    }
}

pub(super) type Verdict = Result<(), &'static str>;

pub(super) struct SteamClose {
    pub steam: SteamClientLease,
    pub permit: Permit,
    pub receipt: Sender<Verdict>,
    pub deadline: Instant,
}

pub(super) enum ExitProof {
    Client(SteamClientLease),
    Game {
        lease: SteamClientLease,
        app: u32,
        members: Vec<ProcessIdentity>,
    },
}

pub(super) enum Delivery {
    EndGame { deadline: Instant },
    Window(wdeck_platform::CheckedClose),
    Nested(Receiver<Verdict>),
    Steam(Receiver<Verdict>),
    SteamComplete,
    WindowDelivered,
}

enum Stage {
    Ready,
    Checking(Receiver<Verdict>),
    Thawing,
    WindowSeat(Receiver<Result<Instant, &'static str>>),
    Sent(Delivery),
    Proving(Receiver<Verdict>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Progress {
    Idle,
    Working {
        current: String,
        stage: &'static str,
        completed: Vec<String>,
    },
    Complete {
        completed: Vec<String>,
    },
    Failed {
        reason: &'static str,
        completed: Vec<String>,
    },
}

#[derive(Default)]
pub(super) struct Execution {
    active: Option<Operation>,
    terminal: Option<Progress>,
}

struct Operation {
    plan: Plan,
    permit: Permit,
    cursor: usize,
    stage: Stage,
    deadline: Instant,
    next_check: Instant,
    completed: Vec<String>,
    exited: HashSet<Uuid>,
    settled_runs: HashSet<Uuid>,
    rejected: Option<&'static str>,
}

impl Drop for Operation {
    fn drop(&mut self) {
        self.permit.revoke();
    }
}

impl Operation {
    fn entry(&self) -> &Entry {
        &self.plan.entries[self.cursor]
    }

    fn owns_local(&self, task: &str, run: Uuid) -> bool {
        self.plan.entries[self.cursor..]
            .iter()
            .any(|entry| entry.task == task && entry.proof == Proof::Local(run))
    }

    fn reject(&mut self, reason: &'static str) {
        self.rejected.get_or_insert(reason);
        self.permit.revoke();
        self.next_check = Instant::now();
    }

    fn progress(&self, label: &'static str) -> Progress {
        Progress::Working {
            current: self.entry().title.clone(),
            stage: label,
            completed: self.completed.clone(),
        }
    }

    fn sent(&mut self, now: Instant, delivery: Delivery) {
        self.deadline = now
            + match delivery {
                Delivery::Steam(_) => wdeck_launcher::STEAM_SHUTDOWN_TIMEOUT + CHECK_TIMEOUT,
                Delivery::Window(_) | Delivery::Nested(_) => WINDOW_TIMEOUT,
                _ => GAME_TIMEOUT,
            };
        self.stage = Stage::Sent(delivery);
    }

    fn next(&mut self) {
        self.completed.push(self.entry().title.clone());
        self.cursor += 1;
        self.stage = Stage::Ready;
        self.deadline = Instant::now() + CHECK_TIMEOUT;
        self.next_check = Instant::now();
    }
}

impl Execution {
    pub(super) fn local_exited(&mut self, task: &str, run: Uuid) {
        if let Some(active) = self.active.as_mut().filter(|a| a.owns_local(task, run)) {
            if active.exited.insert(run)
                && active
                    .plan
                    .entries
                    .get(active.cursor)
                    .is_some_and(|entry| entry.task == task)
            {
                // The window close deadline no longer applies while waiting
                // for an acknowledged exit's archive to finish.
                active.deadline = active.deadline.max(Instant::now() + GAME_TIMEOUT);
            }
        }
    }

    pub(super) fn player_settled(&mut self, task: &str, run: Uuid, failed: bool) {
        if let Some(active) = self.active.as_mut().filter(|a| a.owns_local(task, run)) {
            if active.exited.contains(&run) {
                if failed {
                    // Any remaining game may exit on its own. Invalidate
                    // earlier queued work before the next actor turn.
                    active.reject("存档检查失败");
                } else {
                    active.settled_runs.insert(run);
                }
            }
        }
    }

    pub(super) fn end_delivery(
        &mut self,
        task: &str,
        run: Uuid,
        deadline: Instant,
        result: &wdeck_launcher::Result<wdeck_launcher::EndDelivery>,
    ) {
        use wdeck_launcher::EndDelivery;
        let Some(active) = self
            .active
            .as_mut()
            .filter(|a| a.cursor < a.plan.entries.len())
        else {
            return;
        };
        if !matches!(active.stage, Stage::Sent(Delivery::EndGame { deadline: sent }) if sent == deadline)
            || active.entry().task != task
            || active.entry().action
                != (TaskClose::EndGame {
                    run: run.to_string(),
                })
        {
            return;
        }
        match result {
            Ok(EndDelivery::Complete) => (),
            Ok(EndDelivery::Partial) => active.reject("部分游戏进程未能结束"),
            Err(_) => active.reject("无法确认或停止原游戏进程"),
        }
    }
}

impl Core {
    pub(super) fn switch_plan(&self) -> Plan {
        self.switch_plan_for(None)
    }

    fn switch_plan_for(&self, closing: Option<&Operation>) -> Plan {
        let mut plan = Plan::default();
        let mut keys = self.tasks.groups.keys().collect::<Vec<_>>();
        keys.sort_unstable();
        if self.tasks.local_census_lost {
            plan.blockers.push("暂时无法核对本地游戏进程".into());
        }
        if !self.tasks.unassigned_steam.is_empty() {
            plan.blockers
                .push("Steam 有无法确认归属的游戏，请先退出".into());
        }
        if self.steam_install_pending() {
            plan.blockers.push("Steam 仍有安装任务".into());
        }
        if !self.pending_launch.is_empty() || self.run.steam_starting {
            plan.blockers.push("等待应用完成启动".into());
        }
        for task in keys.into_iter().filter(|key| key.as_str() != "steam") {
            if task.starts_with("app:") {
                continue;
            }
            let mut title = self.task_identity(task).0;
            let own_close = closing.is_some_and(|o| o.entry().task == *task);
            if !own_close && (self.activity.closing(task) || self.pause.awaiting_close(task)) {
                plan.blockers.push(format!("{title} 正在退出"));
                continue;
            }
            let known = self.games.iter().find(|record| record.id() == *task);
            let window = self.tasks.owned_window(task);
            if known.is_none() {
                title = window
                    .filter(|w| !w.title.is_empty())
                    .map(|w| w.title.clone())
                    .or_else(|| {
                        self.tasks
                            .steam_app_id(task)
                            .map(|app| format!("Steam 游戏 {app}"))
                    })
                    .unwrap_or(title);
            }
            let run = known.and_then(|record| self.tasks.game_run(task, record, window));
            let nested = self.tasks.nested.get(task).copied();
            let paused = self.pause.registered(task);
            let proof = if self.tasks.steam_games.contains(task) {
                let tracked = self.tasks.pads.get(task).map(|binding| binding.run);
                if nested.is_some()
                    || paused.is_some_and(|run| tracked != Some(run))
                    || !self.tasks.steam_ready
                    || !self.tasks.steam_census_current
                {
                    plan.blockers
                        .push(format!("{title} 的 Steam 运行归属已变化"));
                    continue;
                }
                self.tasks
                    .steam_lease
                    .as_ref()
                    .zip(self.tasks.steam_app_id(task))
                    .map(|(lease, app)| {
                        let mut members = self.tasks.groups[task].clone();
                        members.sort_unstable_by_key(|p| (p.pid, p.start_ticks));
                        members.dedup();
                        Proof::SteamGame {
                            lease: lease.clone(),
                            app,
                            run: tracked,
                            members,
                        }
                    })
            } else {
                let tracked = self.tasks.local_runs.get(task).copied();
                let agreed = local_run(tracked, run, nested, paused);
                if agreed.is_none() && tracked.or(run).is_some() {
                    plan.blockers.push(format!("{title} 的本地运行归属已变化"));
                    continue;
                }
                agreed.map(Proof::Local)
            };
            let action = if let Some(run) = run.filter(|_| !self.tasks.groups[task].is_empty()) {
                Some(TaskClose::EndGame {
                    run: run.to_string(),
                })
            } else {
                window
                    .filter(|w| !w.dialog())
                    .and_then(|w| self.tasks.window_close(w))
            };
            if let Some((proof, action)) = proof.zip(action) {
                let detail = if matches!(action, TaskClose::EndGame { .. }) {
                    "停止游戏，未保存的进度将丢失"
                } else {
                    "请求关闭窗口，可能需要确认保存"
                };
                plan.entries.push(Entry {
                    task: task.clone(),
                    title,
                    detail,
                    proof,
                    nested,
                    action,
                });
            } else if !own_close {
                let draining = self.tasks.groups[task].is_empty()
                    && self.tasks.local_runs.get(task).is_some_and(|&run| {
                        closing.is_some_and(|operation| operation.owns_local(task, run))
                    });
                if !draining {
                    plan.blockers
                        .push(if window.is_some_and(wdeck_platform::WindowInfo::dialog) {
                            format!("{title} 有待处理的对话框")
                        } else {
                            format!("{title} 无法确认运行实例或关闭权限")
                        });
                }
            }
        }
        plan.entries
            .sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.task.cmp(&b.task)));
        if self.tasks.present("steam") {
            let own_close = closing.is_some_and(|o| o.entry().task == "steam");
            if let Some(lease) = self.tasks.steam_lease.as_ref().filter(|lease| {
                self.tasks.steam_ready
                    && self.tasks.steam_census_current
                    && self.tasks.groups["steam"].contains(&lease.client)
            }) {
                if self.activity.closing("steam") && !own_close {
                    plan.blockers.push("Steam 正在退出".into());
                } else {
                    plan.entries.push(Entry {
                        task: "steam".into(),
                        title: "Steam".into(),
                        action: TaskClose::Steam,
                        detail: "退出客户端",
                        proof: Proof::SteamClient(lease.clone()),
                        nested: None,
                    });
                }
            } else if !own_close {
                plan.blockers.push("无法确认 Steam 客户端的归属".into());
            }
        }
        if closing.is_none() && check_desktops(self.tasks.desktop_runs.values()).is_err() {
            plan.blockers
                .push("无法安全保留所有桌面应用，请先处理部分应用".into());
        }
        disambiguate(&mut plan.entries);
        plan
    }

    pub(super) fn probe_switch_activity(&self, plan: &Plan) -> Result<Receiver<Verdict>> {
        self.queue_switch_probe(plan, None)
            .map_err(anyhow::Error::msg)
    }

    fn queue_switch_probe(
        &self,
        plan: &Plan,
        permit: Option<Permit>,
    ) -> Result<Receiver<Verdict>, &'static str> {
        let (reply, receiver) = bounded(1);
        self.run
            .requests
            .try_send(Start::SwitchProbe {
                probe: Probe::from(plan),
                permit,
                reply,
            })
            .map_err(|_| BUSY)?;
        Ok(receiver)
    }

    pub(super) fn start_switch_close(&mut self, plan: Plan) -> Result<()> {
        ensure!(self.switch_close.active.is_none(), "已有切换任务");
        ensure!(
            plan.blockers.is_empty() && self.switch_plan() == plan,
            "{CHANGED}"
        );
        ensure!(self.pending_player.is_empty(), "等待其他存档检查完成");
        let seat = self.monitor.seat.power_seat().context(NO_SEAT)?;
        let steam = Probe::from(&plan).steam;
        self.switch_close = Execution {
            terminal: None,
            active: Some(Operation {
                plan,
                permit: Permit {
                    allowed: Arc::new(AtomicBool::new(true)),
                    seat,
                    steam,
                },
                cursor: 0,
                stage: Stage::Ready,
                deadline: Instant::now() + CHECK_TIMEOUT,
                next_check: Instant::now(),
                completed: vec![],
                exited: HashSet::new(),
                settled_runs: HashSet::new(),
                rejected: None,
            }),
        };
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fixture_switch_check_due(&mut self) {
        if let Some(active) = self.switch_close.active.as_mut() {
            active.next_check = Instant::now();
        }
    }

    pub(super) fn cancel_switch_close(&mut self, reason: &'static str) {
        if let Some(mut active) = self.switch_close.active.take() {
            active.permit.revoke();
            self.switch_close.terminal = Some(Progress::Failed {
                reason,
                completed: std::mem::take(&mut active.completed),
            });
        }
    }

    pub(super) fn advance_switch_close(&mut self) -> Result<Progress> {
        let Some(mut active) = self.switch_close.active.take() else {
            return Ok(self.switch_close.terminal.clone().unwrap_or(Progress::Idle));
        };
        let now = Instant::now();
        if active.cursor < active.plan.entries.len() && now < active.next_check {
            let progress = active.progress(label(&active));
            self.switch_close.active = Some(active);
            return Ok(progress);
        }
        active.next_check = now + POLL;
        let outcome = self.advance_operation(&mut active, now);
        let progress = match outcome {
            Ok(true) => Progress::Complete {
                completed: std::mem::take(&mut active.completed),
            },
            Err(reason) => Progress::Failed {
                reason,
                completed: std::mem::take(&mut active.completed),
            },
            Ok(false) => {
                let progress = active.progress(label(&active));
                self.switch_close.active = Some(active);
                return Ok(progress);
            }
        };
        self.switch_close.terminal = Some(progress.clone());
        Ok(progress)
    }

    fn advance_operation(
        &mut self,
        active: &mut Operation,
        now: Instant,
    ) -> Result<bool, &'static str> {
        if let Some(reason) = active.rejected {
            return Err(reason);
        }
        if !active.permit.current() {
            return Err(NO_SEAT);
        }
        if active.cursor == active.plan.entries.len() {
            return Ok(true);
        }
        let entry = active.entry();
        if entry
            .window()
            .is_some_and(|window| self.tasks.close_dialog(&entry.task, window).is_some())
        {
            return Err(SAVE_PROMPT);
        }
        if now >= active.deadline {
            return Err(if matches!(active.stage, Stage::Thawing) {
                THAW_TIMEOUT
            } else {
                TIMEOUT
            });
        }

        let current = self.switch_plan_for(Some(active));
        let remaining = &active.plan.entries[active.cursor..];
        if !current.blockers.is_empty()
            || current.entries.iter().any(|observed| {
                !remaining
                    .iter()
                    .any(|planned| planned.same_target(observed))
            })
        {
            // An issued stop can cause the original window to vanish or expose
            // a weaker action while its process and save receipts are in flight.
            let current_entry = current.entries.iter().find(|c| c.task == entry.task);
            let weaker = matches!(active.stage, Stage::Sent(_))
                && matches!(entry.action, TaskClose::EndGame { .. })
                && current_entry.is_some_and(|c| {
                    matches!(c.action, TaskClose::Window { .. }) && c.proof == entry.proof
                });
            if !weaker
                || !current.blockers.is_empty()
                || current
                    .entries
                    .iter()
                    .filter(|c| c.task != entry.task)
                    .any(|c| !remaining.iter().any(|p| p.same_target(c)))
            {
                return Err(CHANGED);
            }
        }
        if let Proof::Local(run) = entry.proof {
            if active.exited.contains(&run) {
                if !active.settled_runs.contains(&run) {
                    return Ok(false);
                }
                active.next();
                return Ok(active.cursor == active.plan.entries.len());
            }
        }

        let unchanged = current
            .entries
            .iter()
            .any(|candidate| entry.same_target(candidate));
        match &active.stage {
            Stage::Ready => {
                if !unchanged {
                    let proof = match &entry.proof {
                        Proof::Local(_) => return Ok(false),
                        Proof::SteamGame {
                            lease,
                            app,
                            members,
                            ..
                        } => ExitProof::Game {
                            lease: lease.clone(),
                            app: *app,
                            members: members.clone(),
                        },
                        Proof::SteamClient(lease) => ExitProof::Client(lease.clone()),
                    };
                    active.stage = Stage::Proving(self.queue_exit_proof(proof)?);
                } else {
                    active.stage = Stage::Checking(
                        self.queue_switch_probe(&current, Some(active.permit.clone()))?,
                    );
                }
            }
            Stage::Checking(reply) => {
                if receive(reply)?.is_none() {
                    return Ok(false);
                }
                if !unchanged {
                    active.stage = Stage::Ready;
                } else {
                    active.stage = Stage::Thawing;
                    active.deadline = now + THAW_LIMIT;
                }
            }
            Stage::Thawing => {
                if !unchanged {
                    return Err(CHANGED);
                }
                if self.wake_for_switch_close(&entry.task) {
                    if entry.window().is_some() && entry.nested.is_none() {
                        let (reply, receiver) = bounded(1);
                        self.run
                            .requests
                            .try_send(Start::SwitchWindowSeat {
                                permit: active.permit.clone(),
                                reply,
                            })
                            .map_err(|_| BUSY)?;
                        active.deadline = now + CHECK_TIMEOUT;
                        active.stage = Stage::WindowSeat(receiver);
                    } else {
                        let delivery =
                            self.deliver_switch_entry(entry, active.permit.clone(), None)?;
                        active.sent(now, delivery);
                    }
                }
            }
            Stage::WindowSeat(reply) => {
                if !unchanged {
                    return Err(CHANGED);
                }
                let Some(deadline) = receive(reply)? else {
                    return Ok(false);
                };
                let delivery =
                    self.deliver_switch_entry(entry, active.permit.clone(), Some(deadline))?;
                active.sent(now, delivery);
            }
            Stage::Sent(delivery) => {
                match delivery {
                    Delivery::Window(request) if request.result() == Some(false) => {
                        return Err(WINDOW_FAILED)
                    }
                    Delivery::Nested(reply) => {
                        // A single successful transport receipt is consumed by a
                        // separate stage so later ticks only await actual exit.
                        if receive(reply)?.is_none() {
                            return Ok(false);
                        }
                        active.stage = Stage::Sent(Delivery::WindowDelivered);
                        return Ok(false);
                    }
                    Delivery::Steam(reply) => {
                        if receive(reply)?.is_some() {
                            active.stage = Stage::Sent(Delivery::SteamComplete);
                        }
                        return Ok(false);
                    }
                    Delivery::SteamComplete => {
                        if !self.tasks.present("steam") {
                            active.next();
                        }
                        return Ok(active.cursor == active.plan.entries.len());
                    }
                    _ => {}
                }
                if !unchanged && !self.tasks.present(&entry.task) {
                    if let Proof::SteamGame {
                        lease,
                        app,
                        members,
                        ..
                    } = &entry.proof
                    {
                        // Only the original lease and a fresh process census
                        // can settle a vanished Steam game group.
                        active.stage = Stage::Proving(self.queue_exit_proof(ExitProof::Game {
                            lease: lease.clone(),
                            app: *app,
                            members: members.clone(),
                        })?);
                    }
                }
            }
            Stage::Proving(reply) => {
                if receive(reply)?.is_some() {
                    active.next();
                }
            }
        }
        Ok(active.cursor == active.plan.entries.len())
    }

    fn queue_exit_proof(&self, proof: ExitProof) -> Result<Receiver<Verdict>, &'static str> {
        let (reply, receiver) = bounded(1);
        self.run
            .requests
            .try_send(Start::SwitchExitProof { proof, reply })
            .map_err(|_| BUSY)?;
        Ok(receiver)
    }

    fn deliver_switch_entry(
        &mut self,
        entry: &Entry,
        permit: Permit,
        x11_valid_until: Option<Instant>,
    ) -> Result<Delivery, &'static str> {
        if let Proof::SteamClient(lease) = &entry.proof {
            let (receipt, receiver) = bounded(1);
            let deadline = Instant::now() + CHECK_TIMEOUT;
            self.request_switch_steam_exit(SteamClose {
                steam: lease.clone(),
                permit,
                receipt,
                deadline,
            })
            .map_err(|_| BUSY)?;
            return Ok(Delivery::Steam(receiver));
        }
        match &entry.action {
            TaskClose::EndGame { run } => {
                let deadline = self
                    .queue_end_game(
                        &entry.task,
                        Uuid::try_parse(run).map_err(|_| CHANGED)?,
                        Some(permit),
                    )
                    .map_err(|_| BUSY)?;
                Ok(Delivery::EndGame { deadline })
            }
            TaskClose::Window { .. } => self
                .send_switch_window_close(
                    entry.close_request().ok_or(CHANGED)?,
                    permit,
                    x11_valid_until,
                )
                .map_err(|_| WINDOW_FAILED),
            _ => Err(CHANGED),
        }
    }

    pub(super) fn switch_apps(&mut self) -> Result<serde_json::Value> {
        let apps: Vec<_> = self.tasks.desktop_runs.values().cloned().collect();
        check_desktops(&apps)?;
        let value = serde_json::to_value(apps)?;
        ensure!(
            serde_json::to_vec(&value)?.len() <= 120 * 1024,
            "desktop application handoff exceeds size limit"
        );
        Ok(value)
    }

    pub(super) fn restore_switch_apps(&self, value: serde_json::Value) -> Result<()> {
        let apps: Vec<DesktopRun> = serde_json::from_value(value)?;
        check_desktops(&apps)?;
        self.run
            .requests
            .try_send(Start::RestoreDesktops(apps))
            .map_err(|_| anyhow::anyhow!("desktop restore queue is full"))?;
        Ok(())
    }
}

fn label(active: &Operation) -> &'static str {
    let entry = active.entry();
    if matches!(entry.proof, Proof::Local(run) if active.exited.contains(&run)) {
        "正在等待存档检查"
    } else if matches!(active.stage, Stage::Thawing) {
        "正在解除暂停"
    } else if matches!(entry.action, TaskClose::Steam) {
        "正在退出 Steam"
    } else {
        "正在关闭应用"
    }
}

fn receive<T>(reply: &Receiver<Result<T, &'static str>>) -> Result<Option<T>, &'static str> {
    match reply.try_recv() {
        Ok(result) => result.map(Some),
        Err(TryRecvError::Empty) => Ok(None),
        Err(TryRecvError::Disconnected) => Err("关闭任务未返回有效回执"),
    }
}

fn local_run(
    tracked: Option<Uuid>,
    stoppable: Option<Uuid>,
    nested: Option<Uuid>,
    paused: Option<Uuid>,
) -> Option<Uuid> {
    let run = tracked.or(stoppable)?;
    [stoppable, nested, paused]
        .into_iter()
        .flatten()
        .all(|candidate| candidate == run)
        .then_some(run)
}

fn disambiguate(entries: &mut [Entry]) {
    let mut totals = HashMap::new();
    for entry in &*entries {
        *totals.entry(entry.title.clone()).or_insert(0) += 1;
    }
    let mut ordinal = HashMap::new();
    for entry in entries {
        let count = totals[&entry.title];
        if count > 1 {
            let number = ordinal.entry(entry.title.clone()).or_insert(0);
            *number += 1;
            entry.title = format!("（{number}/{count}）{}", entry.title);
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DesktopRun {
    pub desktop_id: String,
    pub token: Uuid,
    pub members: Vec<ProcessIdentity>,
}

fn check_desktops<'a>(apps: impl IntoIterator<Item = &'a DesktopRun>) -> Result<()> {
    let mut ids = HashSet::new();
    let mut tokens = HashSet::new();
    let mut members = HashSet::new();
    for app in apps {
        ensure!(
            ids.len() < 128
                && !app.desktop_id.is_empty()
                && app.desktop_id.len() <= 255
                && !app.desktop_id.contains(['/', '\\', '\0'])
                && ids.insert(&app.desktop_id)
                && !app.token.is_nil()
                && tokens.insert(app.token)
                && !app.members.is_empty()
                && app.members.len() <= 64
                && app
                    .members
                    .iter()
                    .all(|p| p.pid > 1 && p.start_ticks != 0 && members.insert(*p)),
            "invalid desktop application handoff"
        );
    }
    ensure!(
        members.len() <= 768,
        "too many application processes to preserve"
    );
    Ok(())
}
