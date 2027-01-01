//! Power transitions try cooperative close first. Only a separately approved
//! snapshot may authorize stopping a managed game. Desktop processes are never
//! signalled by PID; the existing guarded system action handles residual apps.
use super::*;
use crate::tasks::WindowIdentity;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Owner {
    Local(Uuid),
    SteamGame(u32, Option<Uuid>),
    Steam,
    Desktop(Option<Uuid>),
    External,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct App {
    title: String,
    owner: Owner,
    members: Vec<ProcessIdentity>,
    window: Option<WindowIdentity>,
    life: u64,
    dialog: bool,
    delete: bool,
    nested: Option<Uuid>,
    stop: Option<Uuid>,
}

impl App {
    // Ordinary windows can be left to the system. A local game must
    // produce its own exit and archive receipts before the session goes away.
    fn needs_manual_exit(&self) -> bool {
        matches!(self.owner, Owner::Local(_)) && (self.stop.is_none() || self.members.is_empty())
    }

    fn same_run(&self, old: &Self) -> bool {
        self.owner == old.owner
            && self.nested == old.nested
            && match self.owner {
                Owner::External => self.window == old.window,
                Owner::Desktop(None) | Owner::SteamGame(_, None) => {
                    self.members.iter().any(|p| old.members.contains(p))
                }
                _ => true,
            }
    }

    fn graceful(&self, task: &str) -> Option<CloseRequest> {
        if self.dialog || matches!(self.owner, Owner::Steam | Owner::External) {
            return None;
        }
        if let Some(run) = self.nested {
            return Some(CloseRequest::Nested {
                task: task.into(),
                run,
            });
        }
        let w = self.window.filter(|_| self.delete)?;
        Some(CloseRequest::Window {
            life: self.life,
            task: task.into(),
            window: w.window,
            pid: w.pid,
            start_time: w.start_time?,
        })
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    apps: BTreeMap<String, App>,
    steam: Option<SteamClientLease>,
}

impl Snapshot {
    pub(crate) fn empty(&self) -> bool {
        self.apps.is_empty() && self.steam.is_none()
    }

    pub(crate) fn affected(&self) -> impl Iterator<Item = (&str, &'static str)> {
        self.apps.iter().map(|(id, app)| {
            let action = if app.owner == Owner::Steam {
                "请求退出客户端"
            } else if app.dialog {
                SAVE_PROMPT
            } else if app.graceful(id).is_some() {
                "请求正常退出，请先保存进度"
            } else {
                "需要手动退出或另行确认"
            };
            (app.title.as_str(), action)
        })
    }

    fn probe(&self) -> Probe {
        let mut probe = Probe {
            system_exit: true,
            local: BTreeMap::new(),
            steam: self.steam.clone(),
            steam_games: vec![],
        };
        for (task, app) in &self.apps {
            match app.owner {
                Owner::Local(id) => {
                    probe.local.insert(task.clone(), id);
                }
                Owner::SteamGame(id, _) => probe.steam_games.push((id, app.members.clone())),
                _ => {}
            }
        }
        probe
    }

    fn subset_of(&self, approved: &Self) -> bool {
        (self.steam.is_none() || self.steam == approved.steam)
            && self
                .apps
                .iter()
                .all(|(id, app)| approved.apps.get(id).is_some_and(|old| app.same_run(old)))
    }
}

impl Core {
    pub(crate) fn power_apps(&self) -> Result<Snapshot, &'static str> {
        let tasks = &self.tasks;
        if tasks.local_census_lost
            || !tasks.unassigned_steam.is_empty()
            || tasks.present("steam")
                && (!tasks.steam_census_current
                    || !tasks.steam_ready
                    || tasks.steam_lease.is_none())
        {
            return Err("暂时无法核实游戏或 Steam 的运行状态，请稍后重试");
        }
        let mut live = Snapshot {
            steam: tasks.steam_lease.clone(),
            ..Default::default()
        };
        let visible = tasks.visible_tasks();
        for (task, members) in &tasks.groups {
            let window = visible.get(task.as_str()).copied();
            let known = Uuid::try_parse(task)
                .ok()
                .and_then(|id| self.games.iter().find(|r| r.install.id == id));
            let stop = known.and_then(|record| tasks.game_run(task, record, window));
            let paused = self.pause.registered(task);
            let nested = tasks.nested.get(task).copied();
            let owner = if task == "steam" {
                if !live
                    .steam
                    .as_ref()
                    .is_some_and(|s| members.contains(&s.client))
                {
                    return Err(CHANGED);
                }
                Owner::Steam
            } else if task.starts_with("app:") {
                Owner::Desktop(tasks.desktop_runs.get(task).map(|d| d.token))
            } else if let Some(app) = tasks.steam_app_id(task) {
                let tracked = tasks.pads.get(task).map(|p| p.run);
                if live.steam.is_none()
                    || !tasks.steam_census_current
                    || !tasks.steam_ready
                    || nested.is_some()
                    || paused.is_some_and(|r| Some(r) != tracked)
                {
                    return Err(CHANGED);
                }
                Owner::SteamGame(app, tracked)
            } else {
                Owner::Local(
                    local_run(tasks.local_runs.get(task).copied(), stop, nested, paused)
                        .ok_or(CHANGED)?,
                )
            };
            let mut title = self.task_identity(task).0;
            if title == "应用" {
                if let Some(w) = window.filter(|w| !w.title.is_empty()) {
                    title = w.title.clone();
                } else if let Owner::SteamGame(id, _) = owner {
                    title = format!("Steam 游戏 {id}");
                }
            }
            let mut members = members.clone();
            members.sort_unstable_by_key(|p| (p.pid, p.start_ticks));
            members.dedup();
            live.apps.insert(
                task.clone(),
                App {
                    owner,
                    title,
                    members,
                    window: window.map(WindowIdentity::from),
                    life: window.map_or(0, |w| tasks.life(w)),
                    dialog: window.is_some_and(wdeck_platform::WindowInfo::dialog),
                    delete: window.and_then(|w| tasks.window_close(w)).is_some(),
                    nested,
                    stop,
                },
            );
        }
        if !self.managed {
            // Leaving the preview cannot close unrelated desktop windows.
            return Ok(live);
        }
        for window in tasks.external(|w| self.ui.owns(w)) {
            live.apps.insert(
                crate::tasks::Tasks::foreign_id(window),
                App {
                    title: window.title.clone(),
                    owner: Owner::External,
                    members: vec![],
                    window: Some(WindowIdentity::from(window)),
                    life: 0,
                    dialog: false,
                    delete: false,
                    nested: None,
                    stop: None,
                },
            );
        }
        Ok(live)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Normal,
    Force,
    Final,
}

enum Phase {
    Check(Intent, Receiver<Verdict>),
    Thaw,
    Seat(Receiver<Result<Instant, &'static str>>),
    Waiting,
    Review,
    Stopping,
    Steam(Receiver<Verdict>),
    Ready,
}

pub(crate) struct Batch {
    permit: Permit,
    plan: Snapshot,
    phase: Phase,
    deadline: Instant,
    sent: BTreeMap<String, Delivery>,
    reasons: BTreeMap<String, &'static str>,
    exited: HashSet<Uuid>,
    settled_runs: HashSet<Uuid>,
    failed: Option<&'static str>,
    forced: bool,
    steam_attempted: bool,
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.permit.revoke();
    }
}

impl Batch {
    pub(crate) fn begin(
        core: &Core,
        seat: PowerSeat,
        plan: Snapshot,
        drafts: bool,
        action: crate::workers::SystemAction,
    ) -> Result<Self, &'static str> {
        use crate::workers::SystemAction;
        if !matches!(action, SystemAction::Restart | SystemAction::Shutdown)
            && (drafts || !plan.empty())
        {
            return Err(CHANGED);
        }
        let permit = Permit {
            allowed: Arc::new(AtomicBool::new(true)),
            seat,
            steam: plan.steam.clone(),
        };
        let mut batch = Self {
            permit,
            plan,
            phase: Phase::Ready,
            deadline: Instant::now(),
            sent: BTreeMap::new(),
            reasons: BTreeMap::new(),
            exited: HashSet::new(),
            settled_runs: HashSet::new(),
            failed: None,
            forced: false,
            steam_attempted: false,
        };
        let intent = if !drafts && batch.plan.empty() {
            Intent::Final
        } else {
            Intent::Normal
        };
        // Like the system worker, allow an empty logout on hosts where
        // /proc is restricted. It cannot request a close or OS transition.
        if action != SystemAction::Logout {
            batch.check(core, intent)?;
        }
        Ok(batch)
    }

    fn check(&mut self, core: &Core, intent: Intent) -> Verdict {
        let (reply, rx) = bounded(1);
        core.run
            .requests
            .try_send(Start::SwitchProbe {
                probe: self.plan.probe(),
                permit: Some(self.permit.clone()),
                reply,
            })
            .map_err(|_| BUSY)?;
        self.phase = Phase::Check(intent, rx);
        self.deadline = Instant::now() + CHECK_TIMEOUT;
        Ok(())
    }

    pub(crate) fn reviewing(&self) -> bool {
        matches!(self.phase, Phase::Review)
    }
    pub(crate) fn ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }
    pub(crate) fn current(&self, core: &Core) -> bool {
        self.failed.is_none()
            && self.permit.current()
            && core.power_apps().is_ok_and(|s| s == self.plan)
    }

    pub(crate) fn force_blocked(&self) -> bool {
        self.plan.apps.values().any(App::needs_manual_exit)
    }

    pub(crate) fn approve(&mut self, core: &Core) -> Verdict {
        if !self.reviewing()
            || self.force_blocked()
            || !self.current(core)
            || !core.pending_player.is_empty()
        {
            return Err(CHANGED);
        }
        self.forced = true;
        self.check(core, Intent::Force)
    }

    pub(crate) fn status(&self) -> &'static str {
        match self.phase {
            Phase::Check(..) => "正在核对应用和系统更新…",
            Phase::Thaw => "正在解除游戏暂停…",
            Phase::Seat(_) | Phase::Waiting => "正在请求应用退出并等待存档检查…",
            Phase::Stopping => "正在停止已确认的游戏并等待存档检查…",
            Phase::Steam(_) => "正在等待 Steam 退出…",
            Phase::Review => "以下应用尚未退出",
            Phase::Ready => "正在等待系统响应…",
        }
    }

    pub(crate) fn unfinished(&self) -> impl Iterator<Item = (&str, &'static str)> {
        self.plan.apps.iter().map(|(id, app)| {
            let reason = if app.needs_manual_exit() {
                "无法安全停止并完成存档检查，请在游戏内保存并退出后重试"
            } else if app.dialog {
                SAVE_PROMPT
            } else if let Some(&reason) = self.reasons.get(id) {
                reason
            } else if app.owner == Owner::Steam {
                "仍有 Steam 游戏，暂时无法退出客户端"
            } else if app.owner == Owner::External {
                "外部窗口，无法代为关闭"
            } else if self.sent.contains_key(id) {
                "请求关闭后仍在运行"
            } else if app.window.is_none() {
                "后台运行，没有可关闭的窗口"
            } else {
                "应用不支持正常关闭窗口"
            };
            (app.title.as_str(), reason)
        })
    }

    fn reject(&mut self, reason: &'static str) {
        self.failed.get_or_insert(reason);
        self.permit.revoke();
    }

    pub(crate) fn local_exited(&mut self, task: &str, run: Uuid) {
        if self
            .plan
            .apps
            .get(task)
            .is_some_and(|a| a.owner == Owner::Local(run))
            && self.exited.insert(run)
            && matches!(self.phase, Phase::Stopping)
        {
            self.deadline = self.deadline.max(Instant::now() + GAME_TIMEOUT);
        }
    }

    pub(crate) fn player_settled(&mut self, task: &str, run: Uuid, failed: bool) {
        if self.exited.contains(&run)
            && self
                .plan
                .apps
                .get(task)
                .is_some_and(|a| a.owner == Owner::Local(run))
        {
            if failed {
                self.reject("存档检查失败，已取消电源操作");
            } else {
                self.settled_runs.insert(run);
            }
        }
    }

    pub(crate) fn delivery(
        &mut self,
        task: &str,
        run: Uuid,
        deadline: Instant,
        result: &wdeck_launcher::Result<wdeck_launcher::EndDelivery>,
    ) {
        if self
            .plan
            .apps
            .get(task)
            .is_some_and(|a| a.stop == Some(run))
            && matches!(self.sent.get(task),Some(Delivery::EndGame{deadline:d}) if *d==deadline)
            && !matches!(result, Ok(wdeck_launcher::EndDelivery::Complete))
        {
            self.reject("未能安全停止原游戏，请重新确认");
        }
    }

    fn saving(&self, core: &Core, now: &Snapshot) -> bool {
        !core.pending_player.is_empty() || self.plan.apps.iter().any(|(id,app)|{
            matches!(app.owner, Owner::Local(run) if !now.apps.contains_key(id) && !self.settled_runs.contains(&run))
        })
    }

    pub(crate) fn advance(&mut self, core: &mut Core, drafts: bool) -> Verdict {
        if let Some(reason) = self.failed {
            return Err(reason);
        }
        if !self.permit.current() {
            return Err(NO_SEAT);
        }
        let live = core.power_apps()?;
        let now = Instant::now();
        if !live.subset_of(&self.plan) {
            // A desktop exit clears its run before Finished. The display
            // scan can also lag the runtime and still show its old XID.
            // Never act on either observation; await the next scan.
            if matches!(
                self.phase,
                Phase::Waiting | Phase::Stopping | Phase::Steam(_)
            ) && now < self.deadline
                && live.apps.iter().all(|(id, app)| {
                    if let Some(old) = self.plan.apps.get(id) {
                        app.same_run(old)
                            || matches!(old.owner, Owner::Desktop(_))
                                && app.owner == Owner::Desktop(None)
                                && app.members.is_empty()
                    } else {
                        app.owner == Owner::External
                            && self.plan.apps.values().any(|old| old.window == app.window)
                    }
                })
                && live
                    .steam
                    .as_ref()
                    .is_none_or(|s| Some(s) == self.plan.steam.as_ref())
            {
                return Ok(());
            }
            return Err(CHANGED);
        }
        if self.forced
            && live.apps.iter().any(|(id, app)| {
                !matches!(self.sent.get(id), Some(Delivery::EndGame { .. }))
                    && self.plan.apps.get(id) != Some(app)
            })
        {
            return Err(CHANGED);
        }
        let saving = self.saving(core, &live);
        match &self.phase {
            Phase::Review | Phase::Ready => {
                if live != self.plan || saving {
                    return Err(CHANGED);
                }
                return Ok(());
            }
            Phase::Check(intent, rx) => {
                if live != self.plan || saving {
                    return Err(CHANGED);
                }
                if now >= self.deadline {
                    return Err(TIMEOUT);
                }
                if receive(rx)?.is_none() {
                    return Ok(());
                }
                match intent {
                    Intent::Normal => {
                        self.phase = Phase::Thaw;
                        self.deadline = now + THAW_LIMIT;
                    }
                    Intent::Force => {
                        self.phase = Phase::Stopping;
                        self.deadline = now + GAME_TIMEOUT;
                    }
                    Intent::Final => self.phase = Phase::Ready,
                }
                return Ok(());
            }
            Phase::Thaw => {
                let mut waking = false;
                for (task, app) in &live.apps {
                    if app.graceful(task).is_some() && !core.wake_for_switch_close(task) {
                        waking = true;
                    }
                }
                if waking && now < self.deadline {
                    return Ok(());
                }
                let (reply, rx) = bounded(1);
                core.run
                    .requests
                    .try_send(Start::SwitchWindowSeat {
                        permit: self.permit.clone(),
                        reply,
                    })
                    .map_err(|_| BUSY)?;
                self.phase = Phase::Seat(rx);
                self.deadline = now + CHECK_TIMEOUT;
                return Ok(());
            }
            Phase::Seat(rx) => {
                if now >= self.deadline {
                    return Err(TIMEOUT);
                }
                let Some(until) = receive(rx)? else {
                    return Ok(());
                };
                if until <= now {
                    return Err(NO_SEAT);
                }
                for (task, app) in &live.apps {
                    let Some(request) = app.graceful(task) else {
                        continue;
                    };
                    if self.plan.apps[task].window != app.window {
                        return Err(CHANGED);
                    }
                    if core.activity.closing(task) || core.pause.awaiting_close(task) {
                        self.reasons
                            .insert(task.clone(), "已有退出请求，应用仍在运行");
                        continue;
                    }
                    if !core.wake_for_switch_close(task) {
                        self.reasons.insert(task.clone(), THAW_TIMEOUT);
                        continue;
                    }
                    let delivery = core
                        .send_switch_window_close(request, self.permit.clone(), Some(until))
                        .map_err(|_| WINDOW_FAILED)?;
                    self.sent.insert(task.clone(), delivery);
                }
                self.phase = Phase::Waiting;
                self.deadline = now + WINDOW_TIMEOUT;
                return Ok(());
            }
            Phase::Waiting => {
                let mut pending = live.apps.contains_key("steam") && self.steam_attempted;
                for (task, msg) in &self.sent {
                    if live.apps.get(task).is_none_or(|a| a.dialog) {
                        continue;
                    }
                    let failed = match msg {
                        Delivery::Window(req) => req.result() == Some(false),
                        Delivery::Nested(rx) => matches!(rx.try_recv(), Ok(Err(_))),
                        _ => false,
                    };
                    if failed {
                        self.reasons.insert(task.clone(), WINDOW_FAILED);
                    }
                    pending |= !self.reasons.contains_key(task);
                }
                if pending && now < self.deadline {
                    return Ok(());
                }
            }
            Phase::Stopping => {
                // Revalidate all remaining runs before issuing even the
                // first stop. A previous stop may already be draining.
                if live.apps.iter().any(|(task, app)| {
                    app.needs_manual_exit()
                        && !matches!(self.sent.get(task), Some(Delivery::EndGame { .. }))
                }) {
                    return Err(CHANGED);
                }
                if now >= self.deadline {
                    return Err(TIMEOUT);
                }
                for (task, app) in &live.apps {
                    if matches!(
                        app.owner,
                        Owner::Desktop(_) | Owner::External | Owner::Steam
                    ) {
                        continue;
                    }
                    if matches!(self.sent.get(task), Some(Delivery::EndGame { .. })) {
                        return Ok(());
                    }
                    let Some(run) = app.stop else {
                        continue;
                    };
                    if saving || !core.wake_for_switch_close(task) {
                        return Ok(());
                    }
                    let deadline = core
                        .queue_end_game(task, run, Some(self.permit.clone()))
                        .map_err(|_| BUSY)?;
                    self.sent
                        .insert(task.clone(), Delivery::EndGame { deadline });
                    self.deadline = now + GAME_TIMEOUT;
                    return Ok(());
                }
            }
            Phase::Steam(rx) => {
                if now >= self.deadline {
                    return Err(TIMEOUT);
                }
                match receive(rx) {
                    Ok(None) => return Ok(()),
                    Ok(Some(())) if live.apps.contains_key("steam") => {
                        // The acknowledgement travels on a different channel
                        // from Finished. Acknowledge only the observed exit.
                        self.reasons.insert("steam".into(), "仍在等待 Steam 退出");
                        self.phase = Phase::Waiting;
                        self.deadline = now + WINDOW_TIMEOUT;
                        return Ok(());
                    }
                    Err(reason) => {
                        self.reasons.insert("steam".into(), reason);
                    }
                    _ => {}
                }
            }
        }
        if saving {
            if now >= self.deadline + GAME_TIMEOUT {
                return Err(TIMEOUT);
            }
            return Ok(());
        }
        if !self.steam_attempted && !core.tasks.steam_busy(&core.games, &core.pending_launch) {
            if let Some(steam) = live.steam.clone() {
                let (receipt, rx) = bounded(1);
                core.request_switch_steam_exit(SteamClose {
                    steam,
                    permit: self.permit.clone(),
                    receipt,
                    deadline: now + CHECK_TIMEOUT,
                })
                .map_err(|_| BUSY)?;
                self.steam_attempted = true;
                self.phase = Phase::Steam(rx);
                self.deadline = now + wdeck_launcher::STEAM_SHUTDOWN_TIMEOUT + CHECK_TIMEOUT;
                return Ok(());
            }
        }
        self.plan = live;
        if !self.forced && (!self.plan.apps.is_empty() || drafts) {
            self.phase = Phase::Review;
            Ok(())
        } else {
            self.check(core, Intent::Final)
        }
    }
}
