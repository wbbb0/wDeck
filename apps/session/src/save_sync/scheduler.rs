use super::*;

// At most one worker per installation. Leave a slot free for an explicit
// launch when warming the library. Never let a retry overtake a later play.
const WORKERS: usize = 2;
const CHECK_AGE: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(60);

impl Core {
    pub(super) fn request_sync(&mut self, id: Uuid, kind: Kind) {
        self.queue_sync(id, kind, None)
    }
    pub(super) fn queue_sync(&mut self, id: Uuid, kind: Kind, intent: Option<Uuid>) {
        let s = &mut self.sync;
        if intent.is_none()
            && (s.launch.is_some_and(|(game, _)| game == id)
                || s.details.get(&id).is_some_and(|d| d.decision.is_some()))
        {
            return;
        }
        if matches!(kind, Kind::Batch | Kind::Upload)
            && (s
                .queue
                .iter()
                .any(|(other, k, _)| *other == id && !k.silent())
                || s.active.get(&id).is_some_and(|a| !a.kind.silent()))
        {
            return;
        }
        if kind.silent()
            && (s.queue.iter().any(|(other, _, _)| *other == id) || s.active.contains_key(&id))
        {
            return;
        }
        if let Some(a) = s.active.get(&id) {
            if !a.committing && (matches!(kind, Kind::Play | Kind::Local) || a.kind.silent()) {
                a.stop.cancel();
            }
        }
        s.queue.retain(|(i, _, _)| *i != id);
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
            .filter(|r| {
                !r.hidden
                    && r.steam.is_none()
                    && r.available
                    && self.sync_enabled(r.install.id)
                    && self.launch_step_available(r)
            })
            .map(|r| (r.last_played, r.install.id))
            .collect();
        let mut order = ids;
        order.sort_unstable_by(|a, b| b.cmp(a));
        let limit = if kind == Kind::Prefetch {
            12
        } else {
            order.len()
        };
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
                        && !self
                            .sync
                            .details
                            .get(id)
                            .is_some_and(|d| d.decision.is_some())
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
        for &(_, id) in order.iter().take(limit) {
            let op = if kind == Kind::Prefetch && self.track(id).pair.pending {
                Kind::Upload
            } else {
                kind.clone()
            };
            self.request_sync(id, op)
        }
        limit.min(order.len())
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
        if !self.games.iter().any(|r| {
            r.install.id == id && r.steam.is_none() && r.available && self.launch_step_available(r)
        }) {
            return;
        }
        self.request_sync(id, Kind::Prefetch);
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
            // A failed upload survives restarts even for games outside the recent row.
            for game in &self.games {
                let id = game.install.id;
                if !game.hidden
                    && game.available
                    && game.steam.is_none()
                    && self.sync_enabled(id)
                    && self
                        .sync
                        .tracks
                        .get(&id)
                        .is_some_and(|t| t.target == self.save_config.target && t.pair.pending)
                {
                    self.sync.details.entry(id).or_default().retry = Some(now);
                }
            }
        }
        if now >= self.sync.retry || reconnect {
            self.sync.retry = now + Duration::from_secs(5);
            let due: Vec<_> = self
                .sync
                .details
                .iter()
                .filter_map(|(id, d)| d.retry.filter(|t| *t <= now || reconnect).map(|_| *id))
                .collect();
            for id in due {
                if !self.sync.active.contains_key(&id)
                    && !self.sync.queue.iter().any(|x| x.0 == id)
                    && self.sync_enabled(id)
                    && !self.tasks.present(&id.to_string())
                {
                    self.request_sync(id, Kind::Upload)
                }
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
            let (id, kind, intent) = self.sync.queue.remove(pos).unwrap();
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
                .find(|r| {
                    r.install.id == id
                        && r.steam.is_none()
                        && r.install.runner != Runner::Steam
                        && !r.hidden
                })
                .cloned();
            if !matches!(kind, Kind::Test | Kind::Heartbeat(_))
                && !game
                    .as_ref()
                    .is_some_and(|r| r.available && self.launch_step_available(r))
            {
                if let Some(token) = intent {
                    self.cancel_sync_launch();
                    self.cancel_launch_step(id, token, Step::Sync);
                    self.inform("当前游戏状态已变化");
                }
                if kind == Kind::Upload && self.track(id).pair.pending {
                    self.sync.details.entry(id).or_default().retry = Some(Instant::now() + RETRY);
                }
                self.finish_manual(id, &kind, false)?;
                continue;
            }
            let remote = self
                .network
                .sync_remote(self.save_config.target.as_ref().context("no target")?);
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
                pair: self.track(id).pair,
                cache: self.sync.cache.clone(),
                stop: stop.clone(),
                tx: self.sync.tx.clone(),
            };
            self.sync.active.insert(
                id,
                Active {
                    serial,
                    login,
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
                let active = self.sync.active.remove(&id).unwrap();
                self.sync_done(
                    id,
                    active,
                    Err(worker::Failure {
                        message: "无法启动同步任务",
                        local: None,
                    }),
                )?;
                continue;
            }
            if !kind.silent() && kind != Kind::Test {
                let detail = self.sync.details.entry(id).or_default();
                detail.task = Some(match kind {
                    Kind::Upload => card(GameTaskKind::Uploading, "正在上传存档"),
                    Kind::Local => card(GameTaskKind::Idle, "正在准备本地存档"),
                    _ => card(GameTaskKind::Syncing, "正在检查存档"),
                });
                self.sync_refresh(id)?;
            }
        }
        Ok(())
    }
    fn live_sync(&self, id: Uuid, a: &Active) -> bool {
        !a.stop.is_cancelled()
            && self.sync_enabled(id)
            && a.intent.is_none_or(|key| self.launch_active(id, key))
            && (matches!(a.kind, Kind::Test | Kind::Heartbeat(_))
                || self.games.iter().any(|g| {
                    Some(&g.install) == a.install.as_ref()
                        && g.steam.is_none()
                        && g.available
                        && !g.hidden
                        && self.launch_step_available(g)
                }))
    }

    pub(crate) fn sync_message(&mut self, msg: Message) -> Result<()> {
        let serial = match &msg {
            Message::Commit(s, _) | Message::Done(s, _) | Message::Progress(s, _) => *s,
        };
        let Some((&id, active)) = self.sync.active.iter().find(|(_, a)| a.serial == serial) else {
            return Ok(());
        };
        let live = self.live_sync(id, active);
        let current = active.login.as_ref().is_none_or(|auth| {
            auth.current()
                && self
                    .save_config
                    .target
                    .as_ref()
                    .is_some_and(|dir| self.network.available(dir).is_ok())
        });
        match msg {
            Message::Commit(_, grant) => {
                let allow = live && current && active.kind.can_commit();
                if allow {
                    self.sync.active.get_mut(&id).unwrap().committing = true
                }
                let _ = grant.send(allow);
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
                let a = self.sync.active.remove(&id).unwrap();
                if live {
                    let out = if current || matches!(&*reply, Ok(Reply::Local(..))) {
                        *reply
                    } else {
                        Err(worker::Failure {
                            message: "连接已更改，请重试",
                            local: self.sync.details.get(&id).and_then(|d| d.local),
                        })
                    };
                    self.sync_done(id, a, out)?;
                } else {
                    self.finish_manual(id, &a.kind, false)?;
                    if let Some(token) = a.intent.filter(|key| self.sync.launch == Some((id, *key)))
                    {
                        self.cancel_sync_launch();
                        self.cancel_launch_step(id, token, Step::Sync);
                    }
                    if let Some(d) = self.sync.details.get_mut(&id) {
                        d.task = None;
                    }
                    self.sync_refresh(id)?;
                }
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
    fn finish_manual(&mut self, id: Uuid, kind: &Kind, success: bool) -> Result<()> {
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
    fn sync_done(
        &mut self,
        id: Uuid,
        a: Active,
        out: Result<Reply, worker::Failure>,
    ) -> Result<()> {
        if a.kind == Kind::Test {
            self.sync.summary = match out {
                Ok(_) => "连接测试成功",
                Err(e) => e.message,
            }
            .into();
            return self.refresh_save_settings();
        }
        if matches!(a.kind, Kind::Heartbeat(_)) {
            return Ok(());
        }
        let mut track = self.track(id);
        let mut detail = self.sync.details.remove(&id).unwrap_or_default();
        detail.checked = Some(Instant::now());
        detail.retry = None;
        let mut permit = false;
        let mut attention = None;
        let mut success = false;
        match out {
            Err(failure) => {
                detail.local = failure.local;
                detail.groups.clear();
                detail.result = None;
                detail.decision = None;
                detail.task = Some(card(GameTaskKind::Failed, failure.message));
                if a.kind == Kind::Upload || track.pair.pending {
                    detail.retry = Some(Instant::now() + RETRY);
                    attention = Some(failure.message);
                }
            }
            Ok(Reply::Associate(groups, local)) => {
                detail.local = Some(local);
                detail.groups = groups;
                detail.result = None;
                detail.task = Some(card(GameTaskKind::Conflict, "请选择要关联的游戏"));
                attention = Some("请选择要关联的游戏");
            }
            Ok(Reply::Local(base, local)) => {
                detail.local = local;
                // An offline first play must still discover other editions on reconnect.
                track.pair.base = base;
                track.pair.pending = true;
                detail.task = Some(card(GameTaskKind::PendingUpload, "本机游玩，稍后上传"));
                permit = true;
            }
            Ok(Reply::Checked {
                group,
                result,
                peers,
                local,
                registered,
                local_description,
            }) => {
                for device in peers.iter().chain(result.heads.iter().map(|v| &v.device)) {
                    if self.sync.devices.len() < 128 && device.id != self.save_config.device {
                        self.sync.devices.insert(device.id, device.name.clone());
                    }
                }
                let status = result.status;
                detail.local_description = local_description;
                if matches!(status, SyncStatus::Downloaded | SyncStatus::Deleted) {
                    self.archives.close_view(id);
                }
                detail.groups.clear();
                detail.local = Some(match status {
                    SyncStatus::Deleted => false,
                    SyncStatus::Downloaded => true,
                    _ => local,
                });
                let conflict = matches!(status, SyncStatus::Conflict | SyncStatus::Stale);
                let pending = matches!(status, SyncStatus::Ahead);
                if !matches!(a.kind, Kind::Prefetch)
                    || status == SyncStatus::Current && registered && !track.pair.pending
                {
                    if registered {
                        track.pair.group = Some(group);
                    }
                    if result.base.is_some() {
                        track.pair.base.clone_from(&result.base)
                    }
                    if !conflict {
                        track.pair.pending = pending
                    }
                    if matches!(
                        status,
                        SyncStatus::Current
                            | SyncStatus::Uploaded
                            | SyncStatus::Downloaded
                            | SyncStatus::Deleted
                    ) {
                        track.pair.last = worker::now_ms();
                    }
                }
                let task = if conflict {
                    attention = Some("两边都有进度，请选择要保留的存档");
                    card(GameTaskKind::Conflict, "请选择存档")
                } else if pending {
                    card(GameTaskKind::PendingUpload, "等待上传")
                } else if status == SyncStatus::Behind {
                    card(GameTaskKind::Idle, "有更新的存档")
                } else if let Some(device) = peers.first() {
                    card(GameTaskKind::Idle, format!("{} 正在游玩", device.name))
                } else {
                    card(GameTaskKind::Idle, "已同步")
                };
                permit = !conflict && status != SyncStatus::Behind;
                success = permit;
                detail.task = Some(task);
                detail.result = Some(result);
                if success {
                    detail.notified = false;
                    self.notices.retire_task(&format!("save-sync:{id}"));
                }
            }
            _ => return Ok(()),
        }
        if a.kind != Kind::Prefetch || success && track.pair.group.is_some() {
            self.save_track(id, track)?;
        }
        self.sync.details.insert(id, detail);
        self.finish_manual(id, &a.kind, success)?;
        if let Some(intent) = a.intent {
            if permit {
                self.sync_refresh(id)?;
                self.sync.heartbeat = Instant::now();
                return self.release_sync_launch(id, intent);
            }
            if self.pages.view(Role::Home) != Some(View::LaunchSync(id)) {
                self.push(Role::Home, View::LaunchSync(id))?;
            }
        } else if let Some(text) = attention.filter(|_| a.kind != Kind::Prefetch) {
            self.sync_notify(id, text)?;
        }
        self.sync_refresh(id)
    }
}
