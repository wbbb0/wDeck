use super::*;
use std::ffi::OsStr;
use wdeck_saves::{InstallGuard, SaveStore};
use wdeck_storage::{fs::Dir, uninstall::Verified, PathWatch};

const UNINSTALL_REVIEW_REQUIRED: &str = "请先在存档管理中核对未保护的位置与导入进度";
impl Intent {
    pub(super) fn page(&self) -> Page {
        let mut page = Page::new("disk.confirm", "");
        let button = match self {
            Self::Remove(r) => {
                page.title = format!("卸载《{}》？", r.install.name);
                page.note="卸载会删除整个游戏目录，已识别的本机存档将保留。未识别的文件会随目录删除，请先在存档管理中核对。".into();
                page.path("root", "将删除", &r.install.root);
                let kept = if r.install.runner.platform().is_some() {
                    "保留模拟器存档、游戏资料和设置"
                } else {
                    "保留存档、独立前缀、游戏资料和设置"
                };
                page.push(Field::new("kept", kept).readonly());
                "确认卸载"
            }
            Self::Attach(old, new) => {
                page.title = format!("重新关联《{}》？", old.install.name);
                page.note = if old.install.runner.platform().is_some() {
                    "保留原游戏的存档、资料和设置。移除同平台、同本体 ID 的新条目。"
                } else {
                    "沿用原资料、前缀和设置。新条目将移除，沿用本机存档。"
                }
                .into();
                page.push(
                    Field::new("new", &new.install.name)
                        .note(new.id())
                        .readonly(),
                );
                page.path(
                    "entry",
                    "新入口",
                    &new.install.root.join(&new.install.entry),
                );
                "确认关联"
            }
            Self::Retry => {
                page.title = "重试未完成的卸载？".into();
                page.note = "未提交的安装将还原到原位置。已提交的卸载只清理原隔离目录。".into();
                "重试"
            }
        };
        page.confirmation(
            Field::new("back", "取消"),
            Field::new("yes", button),
            Emphasis::Danger,
        )
    }
}

pub(crate) enum Completion {
    Prepared(
        Box<Uninstall>,
        Vec<PathBuf>,
        Result<(Verified, InstallGuard)>,
        u64,
    ),
    Isolated(
        Box<Uninstall>,
        Vec<PathBuf>,
        Result<transaction::Isolated>,
        InstallGuard,
    ),
    Attachment(Vec<PathBuf>, Result<Box<Attachment>>),
    Recovered(Box<Uninstall>, bool, Result<()>),
}

pub(crate) struct Attachment {
    _original: InstallGuard,
    _replacement: InstallGuard,
    watch: PathWatch,
    verified: Instant,
}

pub(super) fn verify_attachment(
    paths: &Paths,
    old: &Record,
    new: &Record,
    protected: &[PathBuf],
) -> Result<Box<Attachment>> {
    let i = &new.install;
    let origin = i.origin.as_ref().context("缺少安装标识")?;
    let library = i.managed.as_ref().context("缺少库标识")?;
    ensure!(
        i.managed_location() && old.can_reattach(new) && old.install.id != i.id,
        "安装类型不匹配"
    );
    let store = SaveStore::open(&paths.saves)?;
    let roots = new.roots(paths);
    let mut replacement = store.lock_for(i.id, &roots, Some(origin))?;
    ensure!(
        store
            .player(&replacement, &roots)?
            .is_seed_only(&Default::default())?,
        "新安装已有独立存档或自定义位置"
    );
    let mut prospective = old.clone();
    prospective.install.root = i.root.clone();
    prospective.install.entry = i.entry.clone();
    let retained = prospective.roots(paths);
    let original =
        store.lock_for_attachment(old.install.id, &retained, origin, &mut replacement)?;
    let preview = store
        .player(&original, &retained)?
        .preview_attachment(&Default::default())?;
    let prefix = paths.prefixes.join(new.id());
    let archive = paths.saves.join(new.id());
    let entry = i.root.join(i.relative_entry()?);
    let cwd = repair::working_path(&old.options.working_dir, i.relative_entry()?)?;
    let working = if cwd.as_os_str().is_empty() {
        i.root.clone()
    } else {
        i.root.join(&cwd)
    };
    let player = archive.join("player");

    let mut watched: Vec<&std::path::Path> = vec![&entry, &working, &prefix, &player];
    if let Some(private) = &roots.emulator {
        watched.push(private);
    }
    for bind in &preview.binds {
        ensure!(
            !entry.starts_with(&bind.target) && !working.starts_with(&bind.target),
            "存档位置覆盖新安装的启动目录"
        );
        watched.push(&bind.target);
        if bind.source.exists() {
            watched.push(&bind.source);
        }
    }
    let watch = PathWatch::new(&watched)?;
    if let Some(private) = &roots.emulator {
        ensure!(
            Dir::open(private)?.entries(1)?.is_empty(),
            "新安装已有模拟器存档或配置"
        );
    }
    ensure!(
        !Dir::open(&paths.prefixes)?.has_name(OsStr::new(&new.id()))?,
        "新安装已有前缀"
    );
    let room = Dir::open(&archive)?;
    for name in room.entries(4)? {
        ensure!(name == "install-lock" || name == "player", "新安装已有存档");
    }
    library.origin.open_verified(&library.root)?;
    wdeck_storage::check_disjoint(
        std::slice::from_ref(&i.root),
        protected,
        &Default::default(),
    )?;
    repair::working_dir(&origin.open_verified(&i.root)?, &cwd)?;
    let file = wdeck_storage::open_installed_entry(&i.root, origin, &entry)?;
    repair::compatible_entry(&file, &entry, i)?;
    watch.check()?;
    Ok(Box::new(Attachment {
        _original: original,
        _replacement: replacement,
        watch,
        verified: Instant::now(),
    }))
}

pub(super) fn prepare(
    paths: &Paths,
    op: &Uninstall,
    protected: &[PathBuf],
) -> Result<(Verified, InstallGuard)> {
    let r = &op.record;
    let proof = op.target().prepare(protected)?;
    ensure!(r.steam.is_none(), "Steam 安装不可卸载");
    let store = SaveStore::open(&paths.saves)?;
    let roots = r.roots(paths);
    let guard = store.lock_for(r.install.id, &roots, Some(op.target().origin))?;
    let report = store.player(&guard, &roots)?.prepare(&Default::default())?;
    ensure!(
        !report.unprotected && report.conflicts.is_empty(),
        UNINSTALL_REVIEW_REQUIRED
    );
    Ok((proof, guard))
}

impl State {
    fn spawn(&mut self, job: impl FnOnce() -> Completion + Send + 'static) -> Result<()> {
        let (tx, rx) = bounded(1);
        thread::Builder::new()
            .name("wdeck-disk-action".into())
            .spawn(move || {
                let _ = tx.send(job());
            })?;
        self.work = rx;
        Ok(())
    }
}

impl Core {
    pub(super) fn disk_in_use(&self, r: &Record) -> bool {
        let id = r.id();
        self.tasks.present(&id)
            || self.preparing_game(r.install.id)
            || self.pending_launch.contains_key(&id)
            || self.monitor.game_launches.contains_key(&id)
            || self.dispatched.contains(&id)
            || self.launching.as_deref() == Some(&id)
            || self.pending_player.contains_key(&id)
            || self.archives.busy_for_repair(r.install.id)
            || self.repairing(r.install.id)
            || self.workflow.editing(&r.install.id)
            || self.workflow.reserves_install(&r.install)
            || self.move_guards.contains_key(&r.install.id)
            || self.workflow.busy()
            || self.updater.prevent_sleep()
            || self.updater.system_busy()
            || self.control.leaving.is_some()
            || self.control.idle.sleep_in_progress(Instant::now())
    }

    fn action_scope(&self, intent: &Intent) -> Result<Vec<PathBuf>> {
        let record = match intent {
            Intent::Remove(r) => r,
            Intent::Attach(old, new) => {
                ensure!(
                    old.can_reattach(new)
                        && !self.disk_in_use(old)
                        && db::detached_get(&self.db, &old.id())?.as_ref() == Some(old)
                        && db::pristine(&self.db, new)?,
                    "新安装已有设置或正在使用"
                );
                new
            }
            Intent::Retry => return Ok(vec![]),
        };
        ensure!(
            db::get(&self.db, &record.id())?.as_ref() == Some(record)
                && !self.disk_in_use(record)
                && record.available
                && record.steam.is_none()
                && record.install.managed_location(),
            "安装已变化或正在使用"
        );
        db::verify_exclusive(&self.db, record)?;
        let mut paths = self.workflow.repair_protected_paths(&record.install);
        // Don't allow a new library container inside the tree being removed.
        if self.workflow.root().starts_with(&record.install.root) {
            anyhow::bail!("安装目录包含当前游戏库");
        }
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }

    pub(super) fn start_disk_action(&mut self, intent: &Intent) -> Result<()> {
        if !matches!(intent, Intent::Retry) && !self.steam_mutations_allowed() {
            self.inform(crate::catalog::STEAM_PROTECTION_INCOMPLETE);
            return Ok(());
        }
        let scope = self.action_scope(intent);
        self.pop(STORAGE)?;
        if self.disk.busy() || self.patch_jobs.busy() || scope.is_err() || !self.admit_task() {
            self.inform("游戏、设置或任务状态已变化，请重新核对");
            return Ok(());
        }
        let protected = scope?;
        let paths = self.paths.clone();
        let managed = self.managed;
        match intent {
            Intent::Remove(r) => {
                ensure!(
                    !self.disk.blocks(r.install.id) && !self.transfers.blocks(r.install.id),
                    "此安装已有未完成的卸载或迁移"
                );
                let op = Box::new(Uninstall::new(r)?);
                let epoch = self.focus.epoch;
                self.disk.spawn(move || {
                    let result = (|| {
                        if managed {
                            update_guard::check()?;
                        }
                        let live = crate::catalog::live_steam_protection(protected.clone())?;
                        prepare(&paths, &op, &live)
                    })();
                    Completion::Prepared(op, protected, result, epoch)
                })?;
            }
            Intent::Attach(old, new) => {
                ensure!(
                    !self.disk.blocks(old.install.id)
                        && !self.disk.blocks(new.install.id)
                        && !self.transfers.blocks(old.install.id)
                        && !self.transfers.blocks(new.install.id),
                    "未完成的卸载"
                );
                let (old, new) = (old.clone(), new.clone());
                self.disk.spawn(move || {
                    let result = (|| {
                        if managed {
                            update_guard::check()?;
                        }
                        let live = crate::catalog::live_steam_protection(protected.clone())?;
                        verify_attachment(&paths, &old, &new, &live)
                    })();
                    Completion::Attachment(protected, result)
                })?;
            }
            Intent::Retry => {
                self.resume_uninstalls()?;
                return self.refresh_disk();
            }
        }
        self.disk.running = Some(Box::new(intent.clone()));
        self.refresh_disk()
    }

    pub(crate) fn resume_uninstalls(&mut self) -> Result<()> {
        self.disk.pending = transaction::pending(&self.db)?;
        self.disk.retry.clone_from(&self.disk.pending);
        self.next_recovery()
    }

    fn next_recovery(&mut self) -> Result<()> {
        if let Some((op, committed)) = self.disk.retry.pop() {
            self.disk.running = Some(Box::new(Intent::Retry));
            self.disk.spawn(move || {
                let result = op.recover(committed);
                Completion::Recovered(Box::new(op), committed, result)
            })?;
        } else {
            self.disk.running = None;
        }
        Ok(())
    }

    fn unchanged(&self, protected: &[PathBuf]) -> Result<()> {
        ensure!(
            self.steam_mutations_allowed(),
            crate::catalog::SteamProtectionIncomplete
        );
        let current = self.disk.running.as_deref().context("操作已失效")?;
        ensure!(
            self.action_scope(current)? == protected,
            "安装保护范围已变化"
        );
        Ok(())
    }

    pub(crate) fn disk_completion(&mut self, event: Option<Completion>) -> Result<()> {
        self.disk.work = crossbeam_channel::never();
        if let Err(err) = self.apply_completion(event) {
            self.disk.running = None;
            self.disk.pending = transaction::pending(&self.db)?;
            self.disk.retry.clear();
            self.disk.message = if !self.disk.pending.is_empty() {
                "卸载事务尚未完成，请检查存储卷并在存储管理中重试。".into()
            } else if err.is::<crate::catalog::SteamProtectionIncomplete>() {
                crate::catalog::STEAM_PROTECTION_INCOMPLETE.into()
            } else if err.to_string() == UNINSTALL_REVIEW_REQUIRED {
                UNINSTALL_REVIEW_REQUIRED.into()
            } else {
                "操作未完成，请核对安装目录、存档、前缀及运行状态。".into()
            };
            self.inform(self.disk.message.clone());
        }
        self.refresh_disk()
    }

    fn apply_completion(&mut self, event: Option<Completion>) -> Result<()> {
        match event.context("工作线程已停止")? {
            Completion::Prepared(op, protected, result, epoch) => {
                let (proof, guard) = match result {
                    Err(e) if e.to_string() == UNINSTALL_REVIEW_REQUIRED => {
                        self.disk.running = None;
                        let id = op.record.install.id;
                        if self.accepts_page_reply(STORAGE, epoch)
                            && self.pages.view(STORAGE) == Some(View::Disk(Screen::Body(id)))
                        {
                            self.open_management(
                                ManagementKind::Saves,
                                Some(id),
                                Some(View::Saves(op.record.id())),
                            )?;
                        }
                        return Err(e);
                    }
                    other => other?,
                };
                self.unchanged(&protected)?;
                op.begin(&self.db)?;
                let managed = self.managed;
                self.disk.spawn(move || {
                    let result = (|| {
                        if managed {
                            update_guard::check()?;
                        }
                        crate::catalog::recheck_steam_scope(
                            &protected,
                            std::iter::once(op.record.install.root.as_path()),
                        )?;
                        op.isolate(proof)
                    })();
                    Completion::Isolated(op, protected, result, guard)
                })?;
            }
            Completion::Isolated(op, protected, result, guard) => {
                // Even if COMMIT reports an I/O error, only the durable journal
                // can decide the direction of filesystem recovery.
                let _ = result.and_then(|proof| {
                    self.unchanged(&protected)?;
                    op.commit(&self.db, proof)
                });
                self.disk.pending = transaction::pending(&self.db)?;
                let committed = self
                    .disk
                    .pending
                    .iter()
                    .find(|(pending, _)| pending.record == op.record)
                    .map(|(_, done)| *done)
                    .context("卸载记录已变化")?;
                if committed {
                    self.reload()?;
                    self.inform("已卸载，存档、前缀和设置已保留");
                } else {
                    self.disk.message = "卸载未完成，正在还原安装目录。".into();
                }
                self.disk.spawn(move || {
                    let result = op.recover(committed);
                    drop(guard);
                    Completion::Recovered(op, committed, result)
                })?;
            }
            Completion::Recovered(op, committed, result) => {
                let done = result.and_then(|()| op.finish(&self.db, committed));
                self.disk.pending = transaction::pending(&self.db)?;
                self.next_recovery()?;
                if !committed && done.is_ok() {
                    self.disk.message = "安装目录已还原，未卸载游戏。".into();
                }
                if done.is_err() {
                    self.disk.message = "卸载事务尚未完成，请检查存储卷并在存储管理中重试。".into();
                    self.inform(self.disk.message.clone());
                }
                self.invalidate_usage(op.record.install.id)?;
            }
            Completion::Attachment(protected, result) => {
                let proof = result?;
                self.unchanged(&protected)?;
                let Some(Intent::Attach(old, new)) = self.disk.running.as_deref() else {
                    anyhow::bail!("关联请求已失效")
                };
                let restored = db::reattach(&self.db, old, new, || {
                    ensure!(
                        proof.verified.elapsed() < Duration::from_secs(2),
                        "核对已过期"
                    );
                    proof.watch.check()
                })?;
                self.disk.running = None;
                self.reload()?;
                self.invalidate_usage(restored.install.id)?;
                self.inform("已关联原游戏，可在存档管理中核对进度");
                if matches!(
                    self.pages.view(STORAGE),
                    Some(View::Disk(Screen::Candidates(id, _))) if id == restored.install.id
                ) {
                    self.pop(STORAGE)?;
                }
            }
        }
        Ok(())
    }
}
