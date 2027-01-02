//! The initial power confirmation grants cooperative close only. A later
//! dangerous action is issued on a new page revision for the precise survivors.
use super::*;
use crate::{
    scene::PowerSeat,
    switch_tasks::power::{Batch, Snapshot},
    workers::SystemAction,
};

mod armada;
pub(crate) use armada::RebootCheck;

const CHANGED: &str = "应用、会话或更新状态已变化，请重新确认";
const WAIT: &str = "请等待启动、存档、更新或其他后台任务完成";

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Review {
    apps: Snapshot,
    downloads: download::ExitReview,
}

#[derive(PartialEq, Eq)]
enum Draft {
    Import {
        task: String,
        title: String,
        policy: wdeck_workflow::ClosePolicy,
        picker: Option<(u64, u64, u64)>,
    },
    File(u64, FilePurpose),
    Patch(PatchTicket, String),
    Editor(&'static str),
}

impl Draft {
    fn row(&self) -> (&str, &'static str) {
        match self {
            Self::Import {
                title,
                picker: Some(_),
                ..
            } => (title, "仍在选择网络来源，当前选择可能丢失"),
            Self::File(_, FilePurpose::Network(_)) => ("网络连接", "新建连接的选择尚未完成"),
            Self::File(..) => ("文件管理", "受托的文件或目录选择尚未完成"),
            Self::Patch(_, title) => (title, "补丁选择或编辑尚未完成"),
            Self::Editor(title) => (title, "有未完成的编辑或选择"),
            Self::Import { title, .. } => (title, "导入草稿尚未完成"),
        }
    }
}

pub(crate) struct Exit {
    role: Role,
    view: View,
    host: Role,
    client: u64,
    epoch: u64,
    seat: PowerSeat,
    action: SystemAction,
    batch: Batch,
    drafts: Vec<Draft>,
    draining: Option<Instant>,
}

impl Exit {
    fn live(&self, core: &Core) -> bool {
        self.seat.current()
            && core.monitor.seat.accepts_input()
            && (core.managed && core.monitor.sequence > 0
                || !core.managed && matches!(&self.view, View::Confirm(key) if key == "exit"))
            && core.focus.confirmed
            && core.focus.page_receiver(self.epoch, self.host) == Some(self.role)
            && !core.monitor.motion.closing(self.epoch)
            && core.ui.epoch(self.host) == Some(self.client)
            && core.pages.view_ref(self.role) == Some(&self.view)
            && core
                .pages
                .permits
                .get(&self.role)
                .is_some_and(|p| p.view == self.view)
            && match &self.view {
                View::Updates(updater::Screen::Reboot(reboot)) => {
                    self.role == UPDATES
                        && core.reboot_current(reboot)
                        && core.focus.base().is_some_and(|base| {
                            core.pages.management_task(UPDATES) == Some(&base.task)
                                && core.management.role(&base.task) == Some(UPDATES)
                        })
                }
                View::Confirm(key) if key == "exit" => {
                    !core.managed && self.action == SystemAction::Logout
                }
                View::Confirm(key) => {
                    SystemAction::parse(key, !wdeck_launcher::gamescope_x86()) == Some(self.action)
                }
                _ => false,
            }
    }

    fn page(&self) -> Page {
        let label = match self.action {
            SystemAction::Shutdown => "关机",
            SystemAction::Restart => "重启",
            SystemAction::Desktop => "进入桌面",
            _ => "退出",
        };
        if !self.batch.reviewing() {
            let mut page = Page::new("power.wait", format!("准备{label}"))
                .style(Style::Confirm)
                .fields([Field::new(
                    "power.status",
                    if self.draining.is_some() {
                        "正在暂停下载并保存进度…"
                    } else {
                        self.batch.status()
                    },
                )
                .readonly()]);
            if self.draining.is_some() || !self.batch.ready() {
                page.push(Field::new("cancel", "取消").cancel());
            }
            return page;
        }
        let blocked = self.batch.force_blocked();
        let mut page = if blocked {
            Page::new("power.blocked", format!("暂时无法{label}"))
                .style(Style::Confirm)
                .note("请先处理无法安全停止的游戏。其他尚未退出的应用不会被强制关闭。")
        } else {
            let mut page = Page::new("power.force", format!("仍要强制{label}？"));
            page.push(
                Field::new("power.loss", "强制退出可能丢失未保存的内容和游戏进度。")
                    .note("选择取消可返回应用保存。已经退出的应用不会自动重新打开。")
                    .readonly(),
            );
            page
        };
        let rows = self
            .batch
            .unfinished()
            .chain(self.drafts.iter().map(Draft::row));
        let mut remaining = EVENT_LIMIT.saturating_sub(16 * 1024);
        for (i, (name, reason)) in rows.enumerate() {
            let Some(room) = remaining.checked_sub(2048 + name.len().saturating_mul(6)) else {
                return Page::new("power.limit", "未退出的应用过多")
                    .style(Style::Confirm)
                    .note("无法完整显示清单，请先处理部分应用。")
                    .fields([Field::new("cancel", "返回").cancel()]);
            };
            remaining = room;
            page.push(
                Field::new(format!("power.item.{i}"), format!("{} · {name}", i + 1))
                    .note(reason)
                    .readonly(),
            );
        }
        if blocked {
            page.push(Field::new("cancel", "返回").cancel());
            return page;
        }
        page.confirmation(
            Field::new("cancel", "取消"),
            Field::new("power.force", format!("强制{label}")),
            Emphasis::Danger,
        )
    }
}

impl Core {
    pub(crate) fn can_leave_unattended(&self) -> bool {
        self.power_blocker().is_none()
            && self.downloads.drained()
            && self
                .exit_review(false)
                .is_ok_and(|review| !review.downloads.affected())
    }

    fn exit_review(&self, close: bool) -> Result<Review, &'static str> {
        let apps = self.power_apps()?;
        if !close
            && (!apps.empty() || !self.power_drafts().is_empty() || self.network.blocks_switch())
        {
            return Err("请先关闭应用并处理未完成的编辑或选择");
        }
        Ok(Review {
            apps,
            downloads: self.download_review(),
        })
    }

    pub(super) fn power_review(&self, view: &View, page: &mut Page) -> Option<Box<Review>> {
        let close = match view {
            View::Confirm(key) if key != "sleep" => matches!(key.as_str(), "off" | "restart"),
            View::Updates(updater::Screen::Reboot(_)) => true,
            _ => return None,
        };
        if !page.field("yes").is_some_and(|f| !f.disabled) {
            return None;
        }
        let review = self.exit_review(close).and_then(|review| {
            let mut remaining = EVENT_LIMIT.saturating_sub(512 * 1024);
            let mut fields = Page::default();
            for (i, (name, action)) in review.apps.affected().enumerate() {
                remaining = remaining
                    .checked_sub(2048 + name.len().saturating_mul(6))
                    .ok_or("无法完整显示关闭清单，请先退出部分应用")?;
                fields.push(
                    Field::new(format!("exit.app.{i}"), name)
                        .note(action)
                        .readonly(),
                );
            }
            review.downloads.append(&mut fields, false);
            page.fields.splice(..0, fields.fields);
            Ok(review)
        });
        match review {
            Ok(review) => Some(Box::new(review)),
            Err(reason) => {
                page.note = reason.into();
                page.fields
                    .iter_mut()
                    .find(|f| f.key == "yes")
                    .unwrap()
                    .disabled = true;
                None
            }
        }
    }

    pub(super) fn power_blocker(&self) -> Option<&'static str> {
        if let Some(reason) = self.download_exit_blocker() {
            return Some(reason);
        }
        if self.switching.exclusive()
            || self.updater.frontend.writing()
            || self.updater.frontend.activating()
            || self.updater.steam_updating()
            || self.update_conflict()
            || self.launching.is_some()
            || self.monitor.launch_intent.is_some()
            || !self.monitor.game_launches.is_empty()
            || !self.move_guards.is_empty()
            || self.control.close_after_focus.is_some()
            || self.control.idle.sleep_in_progress(Instant::now())
        {
            return Some(WAIT);
        }
        if self.repair.running()
            || self.file_requests.checking_selection()
            || !self.pages.proxy.idle()
            || !self.pages.wifi_jobs.is_empty()
            || !self.pages.busy.is_empty()
            || !self.pages.quick_toggles.is_empty()
            || !self.pages.pairing.is_empty()
        {
            return Some("请等待修复、文件选择校验或设备设置完成");
        }
        None
    }

    fn power_drafts(&self) -> Vec<Draft> {
        let mut drafts = Vec::new();
        let mut cards = self.workflow.cards();
        cards.sort_by(|a, b| a.id.cmp(&b.id));
        for card in cards {
            let picker = self.network.picker_for(&card.id);
            if let Some(policy) = self
                .workflow
                .close_policy(&card.id)
                .filter(|p| p.action == ImportClose::DiscardDraft || picker.is_some())
            {
                drafts.push(Draft::Import {
                    task: card.id,
                    title: format!("导入 · {}", card.title),
                    policy,
                    picker,
                });
            }
        }
        drafts.extend(
            self.file_requests
                .open_selections()
                .map(|(id, purpose)| Draft::File(id, purpose)),
        );
        if let Some(ticket) = self.patch_picker_ticket(Role::Files) {
            drafts.push(Draft::Patch(ticket, "游戏补丁 · 选择游戏".into()));
        }
        let mut edits: Vec<_> = self.patches.open_edits().collect();
        edits.sort_by_key(|(ticket, _)| ticket.request);
        drafts.extend(
            edits
                .into_iter()
                .map(|(ticket, name)| Draft::Patch(ticket, format!("游戏补丁 · {name}"))),
        );
        for (held, title) in [
            (self.repair.blocks_switch(), "游戏修复"),
            (self.layouts.has_draft(), "按键布局"),
            (self.pages.proxy.has_draft(), "网络代理"),
            (self.pages.management_editor.is_some(), "设置编辑器"),
            (self.files_tasks.blocks_switch(), "文件管理"),
            (self.steam_list.blocks_switch(), "Steam 清单"),
            (self.archives.blocks_switch(), "存档管理"),
            (self.transfers.blocks_switch(), "移动游戏"),
        ] {
            if held {
                drafts.push(Draft::Editor(title));
            }
        }
        drafts
    }

    #[cfg(test)]
    pub(crate) fn assert_power_draft(&self, name: &str) {
        assert_eq!(self.power_blocker(), None);
        assert!(self.power_drafts().iter().any(|d| d.row().0.contains(name)));
    }

    pub(super) fn begin_power_exit(
        &mut self,
        role: Role,
        action: SystemAction,
        seat: PowerSeat,
        confirmed: Option<&Review>,
    ) -> Result<()> {
        if self.control.power_exit.is_some()
            || !self.pending_player.is_empty()
            || self.power_blocker().is_some()
        {
            return Ok(());
        }
        let host = self.focus.page_host(role);
        let (Some(client), Some(view)) = (self.ui.epoch(host), self.pages.view(role)) else {
            return Ok(());
        };
        let close = matches!(action, SystemAction::Shutdown | SystemAction::Restart);
        let Ok(review) = self.exit_review(close) else {
            return self.render_page(role);
        };
        let approved = if role == UPDATES {
            confirmed
        } else {
            self.pages
                .permits
                .get(&role)
                .and_then(|p| p.power.as_deref())
        };
        if approved != Some(&review) {
            return self.render_page(role);
        }
        let drafts = self.power_drafts();
        let batch = match Batch::begin(self, seat.clone(), review.apps, !drafts.is_empty(), action)
        {
            Ok(batch) => batch,
            Err(error) => {
                self.inform(error);
                return Ok(());
            }
        };
        let exit = Exit {
            role,
            view,
            host,
            client,
            epoch: self.focus.epoch,
            seat,
            action,
            batch,
            drafts,
            draining: (!self.downloads.drained()).then(|| Instant::now() + Duration::from_secs(20)),
        };
        if !exit.live(self) {
            return Ok(());
        }
        if let Err(reason) = self.freeze_downloads() {
            self.inform(reason);
            return Ok(());
        }
        self.pause_for_exit();
        self.control.power_exit = Some(exit);
        self.render_page(role)
    }

    pub(super) fn power_progress(&self, r: Role, view: &View) -> Option<Page> {
        self.control
            .power_exit
            .as_ref()
            .filter(|exit| exit.role == r && &exit.view == view)
            .map(Exit::page)
    }

    pub(super) fn cancel_power(&mut self, role: Role) -> bool {
        if self.control.leaving.is_none()
            && self
                .control
                .power_exit
                .as_ref()
                .is_some_and(|e| e.role == role)
        {
            self.control.power_exit = None;
            self.inform("已取消。已暂停的下载和已退出的应用不会自动恢复");
            return true;
        }
        false
    }

    pub(crate) fn reject_power(&mut self, reason: &'static str) -> Result<()> {
        if let Some(exit) = self.control.power_exit.take() {
            if self.pages.view_ref(exit.role) == Some(&exit.view) {
                self.render_page(exit.role)?;
            }
            self.inform(reason);
        }
        Ok(())
    }

    pub(crate) fn revoke_stale_power(&mut self) -> Result<()> {
        if self.control.leaving.is_none()
            && self
                .control
                .power_exit
                .as_ref()
                .is_some_and(|e| !e.live(self) || self.power_blocker().is_some())
        {
            self.reject_power(CHANGED)?;
        }
        Ok(())
    }

    pub(super) fn force_power(&mut self, role: Role) -> Result<()> {
        let Some(mut exit) = self.control.power_exit.take() else {
            return Ok(());
        };
        if exit.role != role
            || !exit.live(self)
            || self.power_blocker().is_some()
            || exit.drafts != self.power_drafts()
        {
            self.control.power_exit = Some(exit);
            return self.reject_power(CHANGED);
        }
        let result = exit.batch.approve(self);
        self.control.power_exit = Some(exit);
        if let Err(reason) = result {
            return self.reject_power(reason);
        }
        self.render_page(role)
    }

    pub(crate) fn power_tick(&mut self) -> Result<()> {
        if self.control.leaving.is_some() {
            return Ok(());
        }
        self.poll_armada_reboot()?;
        if self.control.power_exit.is_none() {
            // A write may have finished while the first confirmation was
            // visible. Refresh just the affected grant when availability flips.
            for role in [Role::Home, Role::Shell, UPDATES] {
                let key = match self.pages.view_ref(role) {
                    Some(View::Confirm(key)) if key != "sleep" => key,
                    Some(View::Updates(updater::Screen::Reboot(_))) => "restart",
                    _ => continue,
                };
                if self
                    .focus
                    .page_receiver(self.focus.epoch, self.focus.page_host(role))
                    == Some(role)
                    && self.pages.permits.get(&role).is_some_and(|p| {
                        p.wire.field("yes").is_some_and(|yes| {
                            let current = (!self.power_blocked(key))
                                .then(|| self.exit_review(matches!(key, "off" | "restart")).ok())
                                .flatten();
                            yes.disabled != current.is_none()
                                || p.power.as_deref() != current.as_ref()
                        })
                    })
                {
                    self.render_page(role)?;
                }
            }
            return Ok(());
        }
        self.revoke_stale_power()?;
        let Some(mut exit) = self.control.power_exit.take() else {
            return Ok(());
        };
        let role = exit.role;
        let drained = exit.draining.is_some();
        if let Some(deadline) = exit.draining {
            if !self.downloads.drained() {
                self.control.power_exit = Some(exit);
                if Instant::now() >= deadline {
                    return self.reject_power("下载尚未安全暂停，请检查下载管理");
                }
                return Ok(());
            }
            exit.draining = None;
        }
        let status = exit.batch.status();
        let result = if self.power_drafts() != exit.drafts {
            Err(CHANGED)
        } else {
            exit.batch.advance(self, !exit.drafts.is_empty())
        };
        let changed = drained || status != exit.batch.status();
        let ready = exit.batch.ready();
        let action = exit.action;
        let seat = exit.seat.clone();
        self.control.power_exit = Some(exit);
        if let Err(reason) = result {
            return self.reject_power(reason);
        }
        if ready && !self.managed {
            self.done = true;
            return Ok(());
        }
        if ready && role == UPDATES && !self.armada_commit_ready()? {
            return Ok(());
        }
        if ready
            && !self
                .control
                .request_exit(role, action, seat, |w| self.workers.queue(w))
        {
            return self.reject_power("系统正忙，请稍后重试");
        }
        if changed {
            self.render_page(role)?;
        }
        Ok(())
    }

    pub(crate) fn may_finish_power(&self, role: Role, action: SystemAction) -> bool {
        self.control.power_exit.as_ref().is_some_and(|exit| {
            exit.role == role
                && exit.action == action
                && exit.batch.ready()
                && self.downloads.drained()
                && exit.live(self)
                && self.power_blocker().is_none()
                && self.pending_player.is_empty()
                && exit.drafts == self.power_drafts()
                && exit.batch.current(self)
        })
    }

    pub(crate) fn power_local_exited(&mut self, id: &str, run: uuid::Uuid) {
        if let Some(exit) = self.control.power_exit.as_mut() {
            exit.batch.local_exited(id, run);
        }
    }
    pub(crate) fn power_player_settled(&mut self, id: &str, run: uuid::Uuid, failed: bool) {
        if let Some(exit) = self.control.power_exit.as_mut() {
            exit.batch.player_settled(id, run, failed);
        }
    }
    pub(crate) fn power_delivery(
        &mut self,
        id: &str,
        run: uuid::Uuid,
        deadline: Instant,
        receipt: &wdeck_launcher::Result<wdeck_launcher::EndDelivery>,
    ) {
        if let Some(exit) = self.control.power_exit.as_mut() {
            exit.batch.delivery(id, run, deadline, receipt);
        }
    }
}
