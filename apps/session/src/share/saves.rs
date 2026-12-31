//! Session is the sole owner of durable web save receipts and handheld grants.
//! All path access, hashing, installation locking and cleanup run on workers.
use super::*;
use sha2::{Digest, Sha256};
use wdeck_archive_ui::ViewRef;
use wdeck_saves::{player::sharing::Candidate, Cancellation, SaveStore};
use wdeck_share::{
    saves::{self as web, Choice, Game as ExportGame},
    Result as Reply,
};

const KEY: &str = "web-save-candidates-v1";
const MAX_PENDING: usize = 16;
const MAX_PENDING_BYTES: u64 = 1024 * 1024 * 1024;

struct Grant {
    install: Uuid,
    generation: Weak<AtomicBool>,
    choices: Arc<web::Choices>,
}
impl Drop for Grant {
    fn drop(&mut self) {
        self.choices.revoke()
    }
}
impl Grant {
    fn live(&self) -> bool {
        self.choices.live()
            && self
                .generation
                .upgrade()
                .is_some_and(|g| g.load(Ordering::Acquire))
    }
}

#[derive(Default)]
pub(crate) struct State {
    active: Option<(Uuid, Cancellation)>,
    choices: VecDeque<Grant>,
    receipts: std::cell::OnceCell<Vec<Candidate>>,
}

impl State {
    pub(crate) fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub(crate) fn busy_for(&self, id: Uuid) -> bool {
        self.active.as_ref().is_some_and(|(game, _)| *game == id)
    }
    fn visible(&self) -> impl Iterator<Item = &Choice> {
        self.choices
            .iter()
            .filter(|grant| grant.live())
            .flat_map(|grant| &grant.choices.items)
    }
}
impl Drop for State {
    fn drop(&mut self) {
        if let Some((_, stop)) = self.active.take() {
            stop.cancel()
        }
    }
}

fn game_for(record: &db::Record, paths: &Paths) -> Option<ExportGame> {
    let install = &record.install;
    if record.hidden
        || !record.available
        || record.steam.is_some()
        || install.runner == Runner::Steam
        || install.runner.platform().is_some() && install.native_id.is_none()
        || install.relative_entry().is_err()
    {
        return None;
    }
    let origin = install.origin.clone()?;
    let roots = record.roots(paths);
    let binding = Sha256::digest(
        serde_json::to_vec(&(
            install.id,
            install.runner,
            install.native_id,
            install.position_version,
            &origin,
            &install.entry,
            &roots.game,
            &roots.entry_dir,
            &roots.prefix,
            &roots.emulator,
            &paths.saves,
        ))
        .ok()?,
    )
    .into();
    Some(ExportGame {
        install: install.id,
        title: install.name.chars().take(128).collect(),
        roots,
        origin,
        binding,
    })
}

fn check(core: &Core, game: &ExportGame) -> Reply<()> {
    let key = game.install.to_string();
    let record = core
        .games
        .iter()
        .find(|r| r.install.id == game.install)
        .ok_or(Failure::Expired)?;
    if game_for(record, &core.paths).as_ref() != Some(game) {
        return Err(Failure::Expired);
    }
    if !core.archive_available(&key).unwrap_or(false)
        || core.disk_in_use(record)
        || core.sync.locks_player(game.install)
        || core.patch_reserves(record)
        || core
            .monitor
            .launch_intent
            .as_ref()
            .is_some_and(|intent| intent.applies(record))
        || core
            .save_badge(record)
            .is_some_and(|task| task.kind == GameTaskKind::Conflict)
    {
        return Err(Failure::Conflict(
            "请先退出游戏并完成启动、迁移、同步或冲突处理",
        ));
    }
    Ok(())
}

fn check_upload(core: &Core, game: &ExportGame) -> Reply<Vec<Candidate>> {
    let receipts = core.shared_candidates().map_err(|_| Failure::Storage)?;
    if receipts.iter().any(|c| c.install == game.install) {
        return Err(Failure::Conflict("该安装已有待恢复存档，请先在掌机处理"));
    }
    if receipts.len() >= MAX_PENDING {
        return Err(Failure::Conflict("待恢复存档已满，请先在掌机清理"));
    }
    Ok(receipts)
}

impl web::Authority for authority::Authority {
    fn games(&self) -> Reply<Vec<ExportGame>> {
        self.send(|core| {
            Ok(core
                .games
                .iter()
                .filter_map(|r| game_for(r, &core.paths))
                .collect())
        })
    }
    fn check(&self, game: &ExportGame, upload: bool) -> Reply<()> {
        let game = game.clone();
        self.send(move |core| {
            check(core, &game)?;
            if core.share.saves.busy_for(game.install) {
                return Err(Failure::Busy);
            }
            if upload {
                check_upload(core, &game)?;
            }
            Ok(())
        })
    }
    fn retained(&self, id: Uuid) -> Reply<bool> {
        self.send(move |core| {
            Ok(core
                .shared_candidates()
                .map_err(|_| Failure::Storage)?
                .iter()
                .any(|c| c.id == id))
        })
    }
    fn choices(&self, game: &ExportGame, choices: Arc<web::Choices>) -> Reply<()> {
        let game = game.clone();
        let live = Arc::downgrade(&self.generation);
        self.send(move |core| {
            check(core, &game)?;
            let entries = &mut core.share.saves.choices;
            entries.retain(|grant| {
                grant.install != game.install
                    && Weak::ptr_eq(&grant.generation, &live)
                    && grant.live()
            });
            entries.push_front(Grant {
                install: game.install,
                generation: live,
                choices,
            });
            entries.truncate(web::MAX_VIEWS);
            core.share_choices_changed();
            Ok(())
        })
    }
    fn expire_choices(&self) {
        // Expiration needs no game permission. The old listener may already
        // be gone when the actor handles this cleanup.
        let _ = self.gate.send.send(Box::new(|core| {
            let entries = &mut core.share.saves.choices;
            let count = entries.len();
            entries.retain(Grant::live);
            if count != entries.len() {
                core.share_choices_changed()
            }
        }));
    }
    fn record(
        &self,
        game: &ExportGame,
        candidate: Candidate,
        selected: Vec<Arc<AtomicBool>>,
    ) -> Reply<()> {
        let game = game.clone();
        self.send(move |core| {
            check(core, &game)?;
            if !core.admit_task()
                || core.share.saves.busy_for(game.install)
                || candidate.install != game.install
                || selected.iter().any(|flag| {
                    !flag.load(Ordering::Acquire)
                        || !core
                            .share
                            .saves
                            .visible()
                            .any(|c| Arc::ptr_eq(&c.allowed, flag))
                })
            {
                return Err(Failure::Expired);
            }
            let mut all = check_upload(core, &game)?;
            if all
                .iter()
                .any(|c| c.request == candidate.request || c.id == candidate.id)
            {
                return Err(Failure::Invalid);
            }
            if all.iter().map(Candidate::bytes).sum::<u64>() + candidate.bytes() > MAX_PENDING_BYTES
            {
                return Err(Failure::Conflict("待恢复存档空间不足，请先在掌机清理"));
            }
            all.push(candidate);
            core.save_shared_candidates(all)
                .map_err(|_| Failure::Storage)?;
            core.inform("已收到存档，请在存档管理中查看待恢复内容");
            if core
                .pages
                .archive
                .is_some_and(|owner| owner.install == game.install && core.archive_visible(owner))
            {
                let _ = core.render_page(pages::SAVES);
            }
            Ok(())
        })
    }
}

#[derive(Clone, Copy)]
struct Action {
    owner: ViewRef,
    revision: u64,
    epoch: u64,
    candidate: Uuid,
    apply: bool,
}

impl Core {
    pub(crate) fn shared_candidates(&self) -> Result<Vec<Candidate>> {
        let receipts = &self.share.saves.receipts;
        if let Some(items) = receipts.get() {
            return Ok(items.clone());
        }
        let items: Vec<Candidate> = db::preference(&self.db, KEY)?.unwrap_or_default();
        ensure!(items.len() <= MAX_PENDING);
        let _ = receipts.set(items.clone());
        Ok(items)
    }
    fn save_shared_candidates(&mut self, items: Vec<Candidate>) -> Result<()> {
        ensure!(
            db::save_preference(&self.db, KEY, &items)?,
            "cannot record save receipt"
        );
        self.share.saves.receipts = items.into();
        Ok(())
    }
    pub(crate) fn share_choices(&self) -> Vec<(Uuid, String, bool)> {
        self.share
            .saves
            .visible()
            .map(|item| {
                (
                    item.key,
                    item.label.clone(),
                    item.allowed.load(Ordering::Acquire),
                )
            })
            .collect()
    }
    pub(crate) fn toggle_share_choice(
        &mut self,
        role: Role,
        epoch: u64,
        id: u64,
        key: Uuid,
    ) -> Result<()> {
        if role == Role::Files
            && self.share.current.as_ref().is_some_and(|s| {
                (s.role, s.epoch, s.id) == (role, epoch, id)
                    && s.browser.is_some()
                    && self.share_owner_valid(s)
            })
        {
            if let Some(item) = self.share.saves.visible().find(|c| c.key == key) {
                item.allowed.fetch_xor(true, Ordering::AcqRel);
            }
            self.share_choices_changed();
        }
        Ok(())
    }

    fn shared_action_valid(&self, action: Action) -> bool {
        self.archive_visible(action.owner)
            && self
                .archives
                .current_revision(action.owner, action.revision)
            && self.accepts_page_reply(pages::SAVES, action.epoch)
            && self.share_session_active()
    }
    fn shared_action_ready(&self, action: Action, game: &ExportGame, receipt: &Candidate) -> bool {
        self.shared_action_valid(action)
            && check(self, game).is_ok()
            && self
                .archive_binding_matches(&game.install.to_string())
                .unwrap_or(false)
            && self
                .shared_candidates()
                .is_ok_and(|items| items.contains(receipt))
    }

    /// The caller resolves the local confirmation against the current page's
    /// action permit, passing its installation, inner revision and receipt id.
    pub(crate) fn shared_restore(
        &mut self,
        owner: ViewRef,
        revision: u64,
        id: Uuid,
        apply: bool,
    ) -> Result<()> {
        let mut action = Action {
            owner,
            revision,
            epoch: self.focus.epoch,
            candidate: id,
            apply,
        };
        if !self.shared_action_valid(action) {
            return Ok(());
        }
        if self.share.saves.busy() || !self.admit_task() {
            self.inform("请等待当前存档操作完成");
            return self.render_page(pages::SAVES);
        }
        let Some(receipt) = self
            .shared_candidates()?
            .into_iter()
            .find(|c| c.install == owner.install && c.id == id)
        else {
            return self.render_page(pages::SAVES);
        };
        let game = if apply {
            let current = self
                .games
                .iter()
                .find(|r| r.install.id == owner.install)
                .and_then(|r| game_for(r, &self.paths));
            let Some(game) = current.filter(|g| self.shared_action_ready(action, g, &receipt))
            else {
                self.inform("当前无法恢复，请核对游戏、同步状态及存档位置");
                return self.render_page(pages::SAVES);
            };
            Some(game)
        } else {
            None
        };
        let tx = self.share.send.clone();
        let root = self.paths.saves.clone();
        let stop = Cancellation::default();
        let cancel = stop.clone();
        self.share.saves.active = Some((owner.install, stop));
        if let Err(err) = self.render_page(pages::SAVES) {
            self.share.saves.active = None;
            return Err(err);
        }
        let Some(page) = self.archives.page(owner.install) else {
            self.share.saves.active = None;
            return Ok(());
        };
        action.revision = page.revision;
        let started = thread::Builder::new()
            .name("save-return".into())
            .spawn(move || {
                let lease = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || -> Result<Option<wdeck_saves::InstallGuard>> {
                        if let Some(game) = game {
                            let store = SaveStore::open(&root)?;
                            let guard =
                                store.lock_for(game.install, &game.roots, Some(&game.origin))?;
                            let player = store.player(&guard, &game.roots)?;
                            let expected = receipt.clone();
                            let current = game.clone();
                            player.web_restore_or_confirm(
                                game.binding,
                                &receipt,
                                &cancel,
                                || {
                                    let (reply, rx) = bounded(1);
                                    tx.send(Box::new(move |core| {
                                        let allowed = core
                                            .shared_action_ready(action, &current, &expected)
                                            && core.admit_task();
                                        let _ = reply.try_send(allowed);
                                    }))
                                    .map_err(|_| anyhow::anyhow!("session closed"))?;
                                    ensure!(rx.recv_timeout(Duration::from_secs(3))?);
                                    Ok(())
                                },
                            )?;
                            return Ok(Some(guard));
                        }
                        Ok(None)
                    },
                ));
                let result = matches!(lease, Ok(Ok(_)));
                let (reply, rx) = bounded(1);
                if tx
                    .send(Box::new(move |core| {
                        let remove = result && core.finish_shared_action(action).unwrap_or(false);
                        let _ = reply.try_send(remove);
                    }))
                    .is_err()
                {
                    return;
                }
                let accepted = rx.recv() == Ok(true);
                drop(lease);
                let cleanup = if accepted {
                    Some(
                        SaveStore::open(&root)
                            .and_then(|store| receipt.discard(&store))
                            .is_ok(),
                    )
                } else {
                    None
                };
                let _ = tx.send(Box::new(move |core| {
                    core.share.saves.active = None;
                    match cleanup {
                        Some(true) if action.apply => core.inform("已恢复本机存档"),
                        Some(true) => core.inform("已删除待恢复存档"),
                        Some(false) => core.inform("操作已完成，暂存文件需要核对"),
                        None if result && action.apply => {
                            core.inform("本机存档已写入，请核对待恢复记录与同步状态")
                        }
                        None if action.apply => {
                            core.inform("未能恢复，请核对原版本、替换件与可用空间")
                        }
                        None => core.inform("未能删除待恢复记录"),
                    }
                    if core.archive_visible(owner) {
                        let _ = core.render_page(pages::SAVES);
                    }
                }));
            });
        if started.is_err() {
            self.share.saves.active = None;
            self.inform("无法启动存档操作，请稍后重试");
            return self.render_page(pages::SAVES);
        }
        Ok(())
    }

    fn finish_shared_action(&mut self, action: Action) -> Result<bool> {
        if !action.apply && !self.shared_action_valid(action) {
            return Ok(false);
        }
        let mut items = self.shared_candidates()?;
        let Some(at) = items
            .iter()
            .position(|c| c.id == action.candidate && c.install == action.owner.install)
        else {
            return Ok(false);
        };
        if action.apply {
            let recorded = self.shared_save_changed(action.owner.install)?;
            let changes = self.archives.after_restore(action.owner.install);
            self.save_result(changes)?;
            if !recorded || !self.try_invalidate_save_usage(action.owner.install)? {
                return Ok(false);
            }
        }
        items.remove(at);
        self.save_shared_candidates(items)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
