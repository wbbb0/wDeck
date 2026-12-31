use super::*;

// At most one worker per installation. Leave a slot free for an explicit
// launch when warming the library. Never let a retry overtake a later play.
const WORKERS: usize = 2;
const RECENT: usize = 12;
const CHECK_AGE: Duration = Duration::from_secs(30);
pub(super) const RETRY: Duration = Duration::from_secs(60);

impl Core {
    pub(super) fn eligible(&self, r: &db::Record) -> bool {
        !r.hidden
            && r.available
            && r.steam.is_none()
            && r.install.runner != Runner::Steam
            && !r.install.id.is_nil()
            && r.install.origin.is_some()
            && r.install.relative_entry().is_ok()
            && self.sync_enabled(r.install.id)
    }

    // Stable eligibility is checked by callers against the new record, even
    // during a library reload. pump_sync rechecks transient locks at dispatch.
    fn resume_kind(&mut self, id: Uuid, prefetch: bool) -> Option<Kind> {
        if self.sync.launch.is_some_and(|(game, _)| game == id) {
            return None;
        }
        if let Some(detail) = self.sync.details.get_mut(&id).filter(|d| d.awaiting_user()) {
            detail.retry = None;
            detail.task = Some(card(
                GameTaskKind::Conflict,
                if detail.groups.is_empty() {
                    "请选择存档"
                } else {
                    "请选择要关联的游戏"
                },
            ));
            return None;
        }
        let pair = self
            .sync
            .tracks
            .get(&id)
            .and_then(|t| t.pair_at(&self.save_config.target));
        if pair.is_some_and(|p| p.review.is_some()) || self.missed_play(id) {
            Some(Kind::Inspect)
        } else if pair.is_some_and(|p| p.pending) {
            Some(Kind::Upload)
        } else {
            prefetch.then_some(Kind::Prefetch)
        }
    }

    pub(super) fn resume_sync(&mut self, id: Uuid, prefetch: bool) {
        if let Some(kind) = self.resume_kind(id, prefetch) {
            self.request_sync(id, kind);
        }
    }

    pub(super) fn request_sync(&mut self, id: Uuid, kind: Kind) {
        self.queue_sync(id, kind, None)
    }

    fn accepts_sync(
        &self,
        id: Uuid,
        kind: &Kind,
        intent: Option<Uuid>,
        queued_silent: Option<bool>,
    ) -> bool {
        let s = &self.sync;
        if intent.is_none()
            && (s.launch.is_some_and(|(game, _)| game == id)
                || s.details.get(&id).is_some_and(|d| d.decision.is_some()))
        {
            return false;
        }
        let active = s.active.get(&id).filter(|a| !a.stop.is_cancelled());
        if matches!(kind, Kind::Batch | Kind::Upload | Kind::Inspect) {
            return queued_silent != Some(false) && active.is_none_or(|a| a.kind.silent());
        }
        !kind.silent() || queued_silent.is_none() && active.is_none()
    }

    pub(super) fn queue_sync(&mut self, id: Uuid, kind: Kind, intent: Option<Uuid>) {
        let queued = self
            .sync
            .queue
            .iter()
            .find(|v| v.0 == id)
            .map(|v| v.1.silent());
        if self.accepts_sync(id, &kind, intent, queued) {
            if queued.is_some() {
                self.sync.queue.retain(|(i, _, _)| *i != id);
            }
            self.push_sync(id, kind, intent);
        }
    }

    fn push_sync(&mut self, id: Uuid, kind: Kind, intent: Option<Uuid>) {
        let s = &mut self.sync;
        if let Some(a) = s.active.get(&id) {
            if !a.committing && (matches!(kind, Kind::Play | Kind::Local) || a.kind.silent()) {
                a.stop.cancel();
            }
        }
        let task = match kind {
            Kind::Upload => Some(card(GameTaskKind::PendingUpload, "等待上传")),
            Kind::Inspect => Some(card(GameTaskKind::Syncing, "等待核对存档")),
            _ => None,
        };
        if let Some(task) = task {
            s.details.entry(id).or_default().task = Some(task);
        }
        if matches!(
            kind,
            Kind::Play | Kind::Local | Kind::Resolve(_) | Kind::Test
        ) {
            s.queue.push_front((id, kind, intent));
        } else {
            s.queue.push_back((id, kind, intent));
        }
    }

    pub(super) fn enqueue_library(&mut self, kind: Kind) -> usize {
        let ids: Vec<_> = self
            .games
            .iter()
            .filter(|r| self.eligible(r) && (kind != Kind::Batch || self.launch_step_available(r)))
            .map(|r| (r.last_played, r.install.id))
            .collect();
        let mut order = ids;
        order.sort_unstable_by(|a, b| b.cmp(a));
        if kind == Kind::Batch {
            let mut queued: HashSet<_> = self
                .sync
                .queue
                .iter()
                .filter(|(_, op, _)| !op.silent())
                .map(|(id, _, _)| *id)
                .collect();
            queued.extend(
                self.sync
                    .active
                    .iter()
                    .filter(|(_, a)| !a.kind.silent())
                    .map(|(id, _)| *id),
            );
            let batch: HashSet<_> = order
                .iter()
                .map(|(_, id)| *id)
                .filter(|id| {
                    !queued.contains(id)
                        && !self.sync.launch.is_some_and(|(g, _)| g == *id)
                        && !self.sync.details.get(id).is_some_and(Detail::awaiting_user)
                })
                .collect();
            self.sync.queue.retain(|(id, _, _)| !batch.contains(id));
            for (_, id) in order {
                if batch.contains(&id) {
                    self.sync.queue.push_back((id, Kind::Batch, None));
                }
            }
            return batch.len();
        }
        self.resume_library(&order);
        RECENT.min(order.len())
    }

    pub(super) fn resume_library(&mut self, order: &[(i64, Uuid)]) {
        self.resume_batch(
            order
                .iter()
                .enumerate()
                .map(|(n, &(_, id))| (id, n < RECENT)),
        );
    }

    fn resume_batch(&mut self, jobs: impl ExactSizeIterator<Item = (Uuid, bool)>) {
        if jobs.len() == 0 {
            return;
        }
        // Look up each existing job once. A pending upload or inspection may
        // replace a silent request, never an explicit action for that game.
        let mut queued: HashMap<_, _> = self
            .sync
            .queue
            .iter()
            .map(|(id, kind, _)| (*id, kind.silent()))
            .collect();
        let mut ready = Vec::new();
        for (id, prefetch) in jobs {
            let Some(kind) = self.resume_kind(id, prefetch) else {
                continue;
            };
            if self.accepts_sync(id, &kind, None, queued.get(&id).copied()) {
                queued.insert(id, kind.silent());
                ready.push((id, kind));
            }
        }
        if !ready.is_empty() {
            self.sync
                .queue
                .retain(|(id, kind, _)| !kind.silent() || queued[id]);
            for (id, kind) in ready {
                self.push_sync(id, kind, None);
            }
            self.sync
                .queue
                .make_contiguous()
                .sort_by_key(|(_, kind, _)| match kind {
                    Kind::Inspect => 1,
                    Kind::Upload => 2,
                    Kind::Prefetch => 3,
                    _ => 0,
                });
        }
    }
    pub(crate) fn prefetch_game(&mut self, id: Uuid) {
        if !self.sync_enabled(id)
            || self.sync.launch.is_some()
            || self.sync.details.get(&id).is_some_and(|d| {
                d.checked.is_some_and(|t| t.elapsed() < CHECK_AGE) || d.retry.is_some()
            })
        {
            return;
        }
        if !self
            .games
            .iter()
            .any(|r| r.install.id == id && self.eligible(r) && self.launch_step_available(r))
        {
            return;
        }
        self.resume_sync(id, true);
        if let Some(i) = self
            .sync
            .queue
            .iter()
            .position(|v| v.0 == id && v.1 == Kind::Prefetch)
        {
            let queued = self.sync.queue.remove(i).unwrap();
            self.sync.queue.push_front(queued);
        }
    }

    pub(crate) fn sync_tick(&mut self) -> Result<()> {
        let now = Instant::now();
        if now < self.sync.next_tick {
            return Ok(());
        }
        self.reconcile_batch()?;
        self.sync.next_tick =
            now + Duration::from_millis(if self.sync.launch.is_some() { 50 } else { 500 });
        if let Some(View::LaunchSync(id)) = self.pages.view(Role::Home) {
            if self.sync.launch.is_none_or(|(game, _)| game != id) {
                self.pop(Role::Home)?;
            }
        }
        if !self.save_config.enabled || self.save_config.target.is_none() {
            return Ok(());
        }
        if let Some((id, intent)) = self.sync.launch {
            if !self.launch_active(id, intent) {
                self.cancel_sync_launch();
                self.cancel_launch_step(id, intent, Step::Sync);
            } else if self.pages.view(Role::Home) != Some(View::LaunchSync(id))
                && self.sync.active.get(&id).is_some_and(|a| {
                    a.intent == Some(intent) && a.started.elapsed() >= Duration::from_millis(300)
                })
            {
                self.push(Role::Home, View::LaunchSync(id))?;
            }
        }
        let wifi = &self.control.snapshot.wifi_name;
        let reconnect = wifi.is_some() && *wifi != self.sync.last_network;
        self.sync.last_network.clone_from(wifi);
        if self.sync.initial || reconnect {
            self.sync.initial = false;
            self.enqueue_library(Kind::Prefetch);
        }
        if now >= self.sync.retry || reconnect {
            self.sync.retry = now + Duration::from_secs(5);
            let due: HashSet<_> = self
                .sync
                .details
                .iter()
                .filter_map(|(id, d)| d.retry.filter(|t| *t <= now || reconnect).map(|_| *id))
                .collect();
            if !due.is_empty() {
                let mut ready: Vec<_> = self
                    .games
                    .iter()
                    .filter(|g| {
                        due.contains(&g.install.id)
                            && self.eligible(g)
                            && !self.tasks.present(&g.id())
                    })
                    .map(|g| g.install.id)
                    .collect();
                for &id in &ready {
                    if self.missed_play(id) {
                        let mut track = self.track(id);
                        track.pair.pending = true;
                        track.pair.review.get_or_insert(Review::Compare);
                        if self.save_track(id, track)? {
                            self.forget_play(id);
                        } else {
                            self.remember_play(id);
                        }
                    }
                }
                ready.retain(|id| !self.missed_play(*id));
                self.resume_batch(ready.into_iter().map(|id| (id, false)));
            }
        }
        if now >= self.sync.heartbeat {
            self.sync.heartbeat = now + Duration::from_secs(30);
            let running: Vec<_> = self
                .sync
                .tracks
                .iter()
                .filter_map(|(&id, t)| {
                    (t.target == self.save_config.target
                        && t.pair.group.is_some()
                        && self.sync_enabled(id)
                        && self.tasks.present(&id.to_string()))
                    .then_some(id)
                })
                .collect();
            for id in running {
                self.request_sync(id, Kind::Heartbeat(true));
            }
        }
        self.pump_sync()
    }

    pub(super) fn pump_sync(&mut self) -> Result<()> {
        if self.control.leaving.is_some()
            || self.control.power_exit.is_some()
            || self.switching.exclusive()
            || self.done
            || self.updater.frontend.writing()
        {
            return Ok(());
        }
        while self.sync.active.len() < WORKERS {
            let Some(pos) = self.sync.queue.iter().position(|(i, k, _)| {
                !self.sync.active.contains_key(i)
                    && (self.sync.active.is_empty()
                        || matches!(
                            k,
                            Kind::Play | Kind::Local | Kind::Test | Kind::Manual | Kind::Resolve(_)
                        ))
            }) else {
                break;
            };
            let (id, mut kind, intent) = self.sync.queue.remove(pos).unwrap();
            if !self.sync_enabled(id) {
                continue;
            }
            if let Some(token) = intent {
                if !self.launch_active(id, token) {
                    continue;
                }
            } else if matches!(kind, Kind::Play | Kind::Local)
                || self.sync.launch.is_some_and(|(game, _)| game == id)
            {
                continue;
            }
            let game = self
                .games
                .iter()
                .find(|r| r.install.id == id && self.eligible(r))
                .cloned();
            if !matches!(kind, Kind::Test | Kind::Heartbeat(_))
                && !game.as_ref().is_some_and(|r| {
                    self.launch_step_available(r) && !self.share.saves.busy_for(id)
                })
            {
                if let Some(token) = intent {
                    self.cancel_sync_launch();
                    self.cancel_launch_step(id, token, Step::Sync);
                    self.inform("当前游戏状态已变化");
                }
                if self.track(id).pair.pending
                    || self.track(id).pair.review.is_some()
                    || self.missed_play(id)
                {
                    self.sync.details.entry(id).or_default().retry = Some(Instant::now() + RETRY);
                }
                self.finish_manual(id, &kind, false)?;
                continue;
            }
            let target = self.save_config.target.clone().context("no target")?;
            let mut pair = self.track(id).pair;
            if self.missed_play(id) {
                pair.review.get_or_insert(Review::Compare);
                pair.pending = true;
            }
            if pair.review.is_some() && matches!(kind, Kind::Upload | Kind::Prefetch) {
                kind = Kind::Inspect;
            }
            let remote = self.network.sync_remote(&target);
            let login = remote.as_ref().ok().map(|r| r.login_revision());
            let serial = self.sync.serial.wrapping_add(1);
            self.sync.serial = serial;
            let stop = Cancellation::default();
            let task = worker::Job {
                serial,
                kind: kind.clone(),
                roots: game.as_ref().map(|g| g.roots(&self.paths)),
                game: game.clone().map(Box::new),
                saves: self.paths.saves.clone(),
                device: Device {
                    id: self.save_config.device,
                    name: self.save_config.name.clone(),
                },
                remote,
                pair,
                cache: self.sync.cache.clone(),
                stop: stop.clone(),
                tx: self.sync.tx.clone(),
            };
            self.sync.active.insert(
                id,
                Active {
                    serial,
                    login,
                    target,
                    denied: false,
                    kind: kind.clone(),
                    install: game.map(|g| g.install),
                    stop,
                    started: Instant::now(),
                    committing: false,
                    intent,
                },
            );
            if thread::Builder::new()
                .name("player-sync".into())
                .spawn(move || task.perform())
                .is_err()
            {
                self.finish_sync(
                    id,
                    Err(worker::Failure {
                        message: "无法启动同步任务",
                        local: None,
                    }),
                )?;
                continue;
            }
            if !kind.silent() && kind != Kind::Test {
                let detail = self.sync.details.entry(id).or_default();
                detail.retry = None;
                detail.task = Some(match kind {
                    Kind::Upload => card(GameTaskKind::Uploading, "正在上传存档"),
                    Kind::Inspect => card(GameTaskKind::Syncing, "正在核对存档"),
                    Kind::Local => card(GameTaskKind::Idle, "正在准备本地存档"),
                    _ => card(GameTaskKind::Syncing, "正在检查存档"),
                });
                self.sync_refresh(id)?;
            }
        }
        Ok(())
    }
    pub(super) fn live_sync(&self, id: Uuid, a: &Active) -> bool {
        !a.stop.is_cancelled()
            && self.save_config.target.as_ref() == Some(&a.target)
            && self.sync_enabled(id)
            && a.intent.is_none_or(|key| self.launch_active(id, key))
            && (a.kind == Kind::Test
                || self.games.iter().any(|g| {
                    Some(&g.install) == a.install.as_ref()
                        && self.eligible(g)
                        && (matches!(a.kind, Kind::Heartbeat(_))
                            || self.launch_step_available(g) && !self.share.saves.busy_for(id))
                }))
    }
    pub(super) fn login_current(&self, a: &Active) -> bool {
        a.login
            .as_ref()
            .is_some_and(|auth| auth.current() && self.network.available(&a.target).is_ok())
    }

    pub(crate) fn sync_message(&mut self, msg: Message) -> Result<()> {
        let serial = match &msg {
            Message::Commit(s, ..) | Message::Done(s, _) | Message::Progress(s, _) => *s,
        };
        let Some((&id, active)) = self.sync.active.iter().find(|(_, a)| a.serial == serial) else {
            return Ok(());
        };
        let live = self.live_sync(id, active);
        let current = self.login_current(active);
        match msg {
            Message::Commit(_, proof, grant) => {
                let mut allow = live
                    && current
                    && active.kind.can_commit()
                    && !active.denied
                    && proof.device() == self.save_config.device;
                let mut track = self.track(id);
                allow &= (track.pair.review.is_none()
                    || active.committing
                    || matches!(active.kind, Kind::Resolve(_)))
                    && track.pair.group.is_none_or(|group| group == proof.group())
                    && !matches!(&track.pair.review, Some(Review::Commit { proof: first, .. }) if first.group() != proof.group());
                if allow {
                    let install = active
                        .install
                        .as_ref()
                        .context("missing sync installation")?;
                    track.pair.review = Some(Review::Commit {
                        origin: install
                            .origin
                            .clone()
                            .context("missing installation origin")?,
                        position: install.position_version,
                        proof,
                    });
                    allow =
                        self.save_track(id, track)? && self.login_current(&self.sync.active[&id]);
                    let active = self.sync.active.get_mut(&id).unwrap();
                    active.denied = !allow;
                    active.committing |= allow;
                    if allow {
                        // The next stage can invalidate every previously offered
                        // choice. Cancellation must resume inspection, never that ticket.
                        if let Some(detail) = self.sync.details.get_mut(&id) {
                            detail.result = None;
                            detail.groups.clear();
                            detail.decision = None;
                        }
                    }
                }
                let _ = grant.try_send(allow);
            }
            Message::Progress(_, percent) if live && current && !active.kind.silent() => {
                let mut task = if matches!(active.kind, Kind::Play) {
                    card(GameTaskKind::Downloading, "正在下载存档")
                } else if active.kind == Kind::Upload {
                    card(GameTaskKind::Uploading, "正在上传存档")
                } else {
                    card(GameTaskKind::Syncing, "正在同步存档")
                };
                task.percent = percent;
                let d = self.sync.details.entry(id).or_default();
                if d.task
                    .as_ref()
                    .is_some_and(|old| old.kind == task.kind && old.percent == task.percent)
                {
                    return Ok(());
                }
                d.task = Some(task);
                self.sync_refresh(id)?;
            }
            Message::Done(_, reply) => {
                self.finish_sync(id, *reply)?;
                self.pump_sync()?;
            }
            _ => (),
        }
        Ok(())
    }

    fn reconcile_batch(&mut self) -> Result<()> {
        let Some((ids, _)) = &self.sync.manual_all else {
            return Ok(());
        };
        let mut removed = ids.clone();
        for (game, op, _) in &self.sync.queue {
            if *op == Kind::Batch {
                removed.remove(game);
            }
        }
        for (game, task) in &self.sync.active {
            if task.kind == Kind::Batch {
                removed.remove(game);
            }
        }
        for game in removed {
            self.finish_manual(game, &Kind::Batch, false)?;
        }
        Ok(())
    }
    pub(super) fn finish_manual(&mut self, id: Uuid, kind: &Kind, success: bool) -> Result<()> {
        if *kind == Kind::Batch {
            if let Some((ids, failures)) = &mut self.sync.manual_all {
                if !ids.remove(&id) {
                    return Ok(());
                }
                let remaining = ids.len();
                if !success {
                    *failures += 1
                }
                self.sync.summary = if remaining > 0 {
                    format!("剩余 {remaining} 款游戏")
                } else if *failures > 0 {
                    format!("有 {failures} 款游戏需要处理")
                } else {
                    "同步完成".into()
                };
                if remaining == 0 {
                    self.sync.manual_all = None;
                }
                self.refresh_save_settings()?;
            }
        }
        Ok(())
    }
}
