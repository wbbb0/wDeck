use super::*;

impl Core {
    /// The sole exit for a dispatched job. Consume its serial exactly once,
    /// then publish only facts owned by this binding and launch generation.
    pub(super) fn finish_sync(
        &mut self,
        id: Uuid,
        out: Result<Reply, worker::Failure>,
    ) -> Result<()> {
        let a = self.sync.active.remove(&id).context("missing sync job")?;
        if !self.live_sync(id, &a) {
            self.finish_manual(id, &a.kind, false)?;
            if let Some(token) = a.intent.filter(|key| self.sync.launch == Some((id, *key))) {
                self.cancel_sync_launch();
                self.cancel_launch_step(id, token, Step::Sync);
            }
            if !a.stop.is_cancelled() && self.save_config.target.as_ref() == Some(&a.target) {
                if let Some(d) = self.sync.details.get_mut(&id) {
                    d.task = None;
                    d.retry = Some(Instant::now() + scheduler::RETRY);
                }
            }
            return self.sync_refresh(id);
        }
        let expired = !self.login_current(&a) && (a.login.is_some() || out.is_ok());
        let ungranted = !a.committing
            && matches!(&out, Ok(Reply::Checked {result, ..})
            if matches!(result.status, SyncStatus::Uploaded | SyncStatus::Downloaded | SyncStatus::Deleted));
        let out = if a.denied || ungranted || expired && !matches!(out, Ok(Reply::Local(..))) {
            Err(worker::Failure {
                message: if a.denied || ungranted {
                    "无法记录同步状态，未授权写入"
                } else {
                    "连接已更改，请重试"
                },
                local: self.sync.details.get(&id).and_then(|d| d.local),
            })
        } else {
            out
        };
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
        let review = track.pair.review.is_some() || self.missed_play(id);
        let mut detail = self.sync.details.remove(&id).unwrap_or_default();
        detail.checked = Some(Instant::now());
        detail.retry = None;
        let mut permit = false;
        let mut attention = None;
        let mut success = false;
        let mut applied = false;
        let mut local_only = false;
        match out {
            Err(failure)
                if a.denied
                    && !a.committing
                    && matches!(a.kind, Kind::Resolve(_))
                    && detail.result.is_some() =>
            {
                // No external action was granted. Keep the original choices;
                // the worker still rechecks the ticket on confirmation.
                detail.task = Some(card(GameTaskKind::Conflict, failure.message));
                attention = Some(failure.message);
            }
            Err(failure) => {
                detail.local = failure.local;
                detail.groups.clear();
                detail.result = None;
                detail.decision = None;
                detail.task = Some(card(
                    GameTaskKind::Failed,
                    if review {
                        format!("{}，存档有待核对", failure.message)
                    } else {
                        failure.message.into()
                    },
                ));
                if a.kind == Kind::Upload || track.pair.pending || review {
                    detail.retry = Some(Instant::now() + scheduler::RETRY);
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
                local_only = true;
                if base.is_some() && !review {
                    track.pair.base = base;
                } else if base.is_none() || self.missed_play(id) {
                    track.pair.review.get_or_insert(Review::Compare);
                }
                track.pair.pending = true;
                detail.task = Some(card(
                    GameTaskKind::PendingUpload,
                    if track.pair.review.is_some() {
                        "本机游玩，稍后核对"
                    } else {
                        "本机游玩，稍后上传"
                    },
                ));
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
                    applied = true;
                }
                detail.groups.clear();
                detail.local = Some(match status {
                    SyncStatus::Deleted => false,
                    SyncStatus::Downloaded => true,
                    _ => local,
                });
                let conflict = matches!(status, SyncStatus::Conflict | SyncStatus::Stale);
                let pending = status == SyncStatus::Ahead;
                if a.kind != Kind::Prefetch
                    || status == SyncStatus::Current && registered && !track.pair.pending
                {
                    // An unresolved post-crash inspection is only a new ticket:
                    // it cannot grant association, forget the old branch or release play.
                    if !(review && conflict && !a.committing) {
                        if registered {
                            track.pair.group = Some(group);
                        }
                        if result.base.is_some() {
                            track.pair.base.clone_from(&result.base);
                        }
                        track.pair.review = (conflict && (track.pair.pending || a.committing))
                            .then_some(Review::Compare);
                        if !conflict {
                            // A foreground handoff records its exit obligation in
                            // the same transaction, before the game is dispatched.
                            track.pair.pending =
                                pending || a.intent.is_some() && status != SyncStatus::Behind;
                        }
                        if matches!(
                            status,
                            SyncStatus::Uploaded | SyncStatus::Downloaded | SyncStatus::Deleted
                        ) || status == SyncStatus::Current
                            && (a.committing
                                || review
                                || !track.pair.pending && self.track(id).pair.pending)
                        {
                            track.pair.last = worker::now_ms();
                        }
                    }
                }
                let task = if conflict {
                    attention = Some("两边都有进度，请选择要保留的存档");
                    card(GameTaskKind::Conflict, "请选择存档")
                } else if pending && a.kind == Kind::Prefetch {
                    card(GameTaskKind::Idle, "本机有新进度")
                } else if pending {
                    if a.intent.is_none() {
                        detail.retry = Some(Instant::now() + scheduler::RETRY);
                    }
                    card(GameTaskKind::PendingUpload, "等待上传")
                } else if status == SyncStatus::Behind {
                    card(GameTaskKind::Idle, "有更新的存档")
                } else if let Some(device) = peers.first() {
                    card(GameTaskKind::Idle, format!("{} 正在游玩", device.name))
                } else {
                    card(GameTaskKind::Idle, "已同步")
                };
                permit = !conflict && status != SyncStatus::Behind;
                // Ahead may release play. A read-only check did not finish
                // the upload on behalf of a manual batch.
                success = permit && !pending;
                detail.task = Some(task);
                detail.result = Some(result);
            }
            _ => anyhow::bail!("unexpected sync reply"),
        }
        if applied {
            self.archives.close_view(id);
        }
        if !self.save_track(id, track)? {
            // A publication/apply grant has already left durable review
            // evidence. Never acknowledge success from an uncommitted pair.
            success = false;
            permit = local_only;
            detail.result = None;
            detail.groups.clear();
            detail.decision = None;
            let message = if review || a.committing {
                "无法保存同步结果，存档有待核对"
            } else {
                "无法记录同步状态，请重试"
            };
            detail.task = Some(card(GameTaskKind::Failed, message));
            if local_only {
                self.remember_play(id);
            }
            if review || local_only || self.track(id).pair.pending {
                detail.retry = Some(Instant::now() + scheduler::RETRY);
            }
            attention = Some(message);
        } else if permit {
            detail.notified = false;
            self.forget_play(id);
            self.notices.retire_task(&format!("save-sync:{id}"));
        }
        self.sync.details.insert(id, detail);
        self.finish_manual(id, &a.kind, success)?;
        if let Some(intent) = a.intent {
            if permit {
                if let Some(message) = attention {
                    self.sync_notify(id, message)?;
                }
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
