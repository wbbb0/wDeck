//! One foreground review owns the entire close grant. Neither an installer
//! receipt nor a notification has authority to close even a single window.
use super::*;
use crate::handoff::{Channel, Proof, Startup};
use crate::scene::PowerSeat;
use crate::switch_tasks::{Plan, Progress};
use crate::updater::Screen;
use crate::workers::SystemAction;
use std::sync::Arc;

const CHANGED: &str = "应用、会话或版本已变化，请重新核对";
const CANCELLED: &str = "已中止切换。已暂停的下载和已关闭的应用不会自动恢复";
const REFUSED: &str = "未能核实当前安装、游戏库或常驻组件。下次进入 wDeck 生效";
const LIMIT: &str = "关闭清单过长，请先手动处理部分应用";
const WAIT: &str = "请等待正在进行的启动、存档检查和后台任务完成";

#[derive(Default)]
pub(crate) struct State {
    pub(crate) channel: Option<Arc<Channel>>,
    lock: Option<fs::File>,
    activating: bool,
    incoming: bool,
    pub(crate) restore_pending: bool,
    activation_ack: Option<Receiver<Result<bool>>>,
    install_page: Option<(Origin, View)>,
    link: Option<(String, u64)>,
    review: Option<Review>,
    // At most one bounded supervisor exchange, even on rapid cancel/reopen.
    job: Option<Receiver<(u64, Outcome)>>,
}

// Evaluate this once during startup, before admitting any application work.
// A partial registration needs recovery too. It must not be treated as a
// pristine installation simply because one file is missing.
pub(crate) fn registered(paths: &Paths) -> Result<bool> {
    let base = paths.home.join(".local/share/wdeck");
    for file in ["update-state.json", "update-trust.json"] {
        match base.join(file).symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

impl State {
    pub(crate) fn gate_activation(&mut self) {
        self.activating = true;
    }

    pub(super) fn supported(&self) -> bool {
        self.channel.is_some() && !self.activating
    }

    pub(crate) fn blocks_commands(&self) -> bool {
        self.activating || self.review.as_ref().is_some_and(|r| r.phase.sealed())
    }

    pub(crate) fn exclusive(&self) -> bool {
        self.activating || self.review.as_ref().is_some_and(|r| r.phase.exclusive())
    }
}

#[derive(Clone)]
struct Origin {
    task: String,
    client: u64,
    epoch: u64,
    seat: PowerSeat,
}

impl Origin {
    fn current(core: &Core) -> Option<Self> {
        let active = core.focus.active()?;
        let origin = Self {
            task: active.task,
            client: core.ui.epoch(UPDATES)?,
            epoch: core.focus.epoch,
            seat: core.monitor.seat.power_seat()?,
        };
        origin.live(core).then_some(origin)
    }

    fn live(&self, core: &Core) -> bool {
        self.seat.current()
            && core.monitor.seat.accepts_input()
            && core.focus.confirmed
            && core.focus.valid(self.epoch, UPDATES)
            && !core.monitor.motion.closing(self.epoch)
            && core.ui.epoch(UPDATES) == Some(self.client)
            && core.pages.management_task(UPDATES) == Some(&self.task)
            && core.management.role(&self.task) == Some(UPDATES)
            && core.focus.base().is_some_and(|base| base.task == self.task)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Inspect,
    Ready,
    Confirmed,
    Draining(Instant),
    Closing,
    FinalCheck,
    Arming,
    Armed(Instant),
    Failed,
}
impl Phase {
    fn exclusive(self) -> bool {
        matches!(
            self,
            Self::Confirmed
                | Self::Draining(_)
                | Self::Closing
                | Self::FinalCheck
                | Self::Arming
                | Self::Armed(_)
        )
    }
    fn sealed(self) -> bool {
        matches!(self, Self::Arming | Self::Armed(_))
    }
}

struct Review {
    origin: Origin,
    id: u64,
    target: String,
    plan: Plan,
    downloads: download::ExitReview,
    proof: Option<Proof>,
    phase: Phase,
    status: String,
    completed: Vec<String>,
}

enum Outcome {
    Checked(Box<Proof>),
    Armed(Instant),
    Aborted,
    Failed(&'static str),
}

fn fits(plan: &Plan) -> bool {
    // Each field has a bounded wire envelope. A serialized byte of plain
    // text expands to at most six bytes, including JSON control escapes.
    // Also reserve space for all 64 unfinished downloads and their labels.
    let mut remaining = EVENT_LIMIT.saturating_sub(512 * 1024);
    for text in plan.entries.iter().map(|e| &e.title).chain(&plan.blockers) {
        let Some(room) = remaining.checked_sub(2048 + text.len().saturating_mul(6)) else {
            return false;
        };
        remaining = room;
    }
    true
}

fn review_page(review: &Review) -> Page {
    let mut page = Page::new("updates.switch", format!("现在切换到 {}？", review.target));
    page.revision = review.id;
    page.cursor_request = review.id;
    page.push(
        Field::new(
            "switch.keep",
            "普通桌面应用会继续运行，wDeck 内置界面将重新打开。",
        )
        .readonly(),
    );
    let ready = review.phase == Phase::Ready;
    let mut danger = false;
    let entries = &review.plan.entries;
    let complete = fits(&review.plan);
    if !complete {
        page.push(Field::new("switch.limit", LIMIT).readonly());
    } else if review.phase.exclusive() || review.phase == Phase::Failed {
        for (index, title) in review.completed.iter().enumerate() {
            page.push(
                Field::new(format!("switch.done.{index}"), title)
                    .value("已结束")
                    .readonly(),
            );
        }
    } else {
        if entries.is_empty() && review.plan.blockers.is_empty() {
            page.push(Field::new("switch.empty", "无需关闭外部应用").readonly());
        }
        for (index, entry) in entries.iter().enumerate() {
            danger |= matches!(entry.action, TaskClose::EndGame { .. });
            let mut field = Field::new(format!("switch.entry.{index}"), &entry.title)
                .note(entry.detail)
                .readonly();
            if index == 0 {
                field = field.section(format!("将关闭 {} 个应用", entries.len()));
            }
            page.push(field);
        }
    }
    if complete {
        if !review.phase.exclusive() && review.phase != Phase::Failed {
            review.downloads.append(&mut page, true);
        }
        for (index, blocker) in review.plan.blockers.iter().enumerate() {
            page.push(Field::new(format!("switch.blocked.{index}"), blocker).readonly());
        }
    }
    if !review.status.is_empty() {
        page.push(Field::new("switch.status", &review.status).readonly());
    }
    page.push(
        Field::new("switch.recovery", "新版启动失败时，将尝试恢复当前版本。")
            .note("已经关闭的应用不会自动重开。")
            .readonly(),
    );
    let accept = if danger {
        "停止游戏并切换"
    } else if entries.is_empty() && review.downloads.affected() {
        "确认并切换"
    } else if entries.is_empty() {
        "立即切换"
    } else {
        "关闭并切换"
    };
    if review.phase.exclusive() || review.phase == Phase::Failed {
        page.style = Style::Confirm;
        if !review.phase.sealed() {
            page.push(
                Field::new(
                    "cancel",
                    if review.phase == Phase::Failed {
                        "返回"
                    } else {
                        "中止切换"
                    },
                )
                .cancel(),
            );
        }
        return page;
    }
    page.confirmation(
        Field::new("cancel", "稍后"),
        Field::new("yes", accept).off(!ready || !review.plan.blockers.is_empty() || !complete),
        if danger {
            Emphasis::Danger
        } else {
            Emphasis::Primary
        },
    )
}

impl Core {
    pub(crate) fn attach_handoff(&mut self, startup: Startup, lock: fs::File) -> Result<()> {
        self.switching.channel = Some(startup.channel);
        self.switching.lock = Some(lock);
        self.switching.incoming = startup.activating;
        self.switching.activating |= startup.activating;
        if let Some(apps) = startup.desktop {
            self.switching.restore_pending = true;
            self.restore_switch_apps(apps)?;
        }
        Ok(())
    }

    pub(crate) fn mark_switch_desktops_restored(&mut self) -> Result<()> {
        self.switching.restore_pending = false;
        self.release_frame_output()
    }

    pub(crate) fn activate_running_core(&mut self) -> Result<()> {
        let required = self.switching.activating;
        if self.updater.frontend.running().is_some() || required {
            let started = self.updater.frontend.activate(self.switching.incoming);
            ensure!(started || !required, "missing local activation");
        }
        Ok(())
    }

    pub(crate) fn finish_core_activation(&mut self, ok: bool) -> Result<()> {
        if self.switching.activating {
            ensure!(
                ok && self.monitor.sequence > 0 && self.monitor.seat.accepts_input(),
                "local activation failed"
            );
            if !self.switching.incoming {
                self.switching.activating = false;
                return self.resume_uninstalls();
            }
            let channel = self.switching.channel.clone().context("missing handoff")?;
            let (tx, rx) = bounded(1);
            thread::Builder::new()
                .name("core-activated".into())
                .spawn(move || {
                    let _ = tx.send(channel.activated());
                })?;
            self.switching.activation_ack = Some(rx);
        }
        Ok(())
    }

    pub(super) fn remember_install_page(&mut self) {
        self.switching.install_page = Origin::current(self).zip(self.pages.view(UPDATES));
    }

    fn can_switch_in_place(&self) -> bool {
        self.switching.supported() && !self.frontend_relogin_required()
    }

    pub(crate) fn offer_installed_switch(&mut self) -> Result<bool> {
        if self
            .switching
            .install_page
            .take()
            .is_some_and(|(origin, view)| {
                origin.live(self) && self.pages.view_ref(UPDATES) == Some(&view)
            })
            && self.can_switch_in_place()
        {
            self.open_core_switch()?;
            return Ok(self.switching.review.is_some());
        }
        Ok(false)
    }

    pub(super) fn schedule_switch_link(&mut self) {
        if self.can_switch_in_place() {
            self.switching.link = self
                .pages
                .management_task(UPDATES)
                .map(|task| (task.to_owned(), self.focus.epoch));
        }
    }

    pub(super) fn core_switch_page(&self) -> Page {
        self.switching.review.as_ref().map_or_else(
            || {
                Page::new("updates.switch", "切换已取消")
                    .style(Style::Confirm)
                    .fields([Field::new("cancel", "返回").cancel()])
            },
            review_page,
        )
    }

    fn switch_blocker(&self, closing: bool) -> Option<&'static str> {
        if !self.managed
            || self.monitor.sequence == 0
            || !self.monitor.controls_ready()
            || !self.monitor.seat.accepts_input()
            || !self.can_switch_in_place()
        {
            return Some("当前会话不支持立即切换，下次进入 wDeck 生效");
        }
        if self.control.idle.sleep_in_progress(Instant::now())
            || self.control.leaving.is_some()
            || self.updater.frontend.busy()
            || self.updater.steam_updating()
            || self.update_conflict()
            || self.launching.is_some()
            || self.monitor.launch_intent.is_some()
            || !self.monitor.game_launches.is_empty()
            || !self.move_guards.is_empty()
            || (!closing
                && (!self.pending_player.is_empty() || self.control.close_after_focus.is_some()))
        {
            return Some(WAIT);
        }
        if let Some(reason) = self.download_exit_blocker() {
            return Some(reason);
        }
        if !self.workflow.can_release_ui() || self.imports.any_open() {
            return Some("请先完成导入向导或处理导入草稿");
        }
        if self.file_requests.has_delegation()
            || self.files_tasks.blocks_switch()
            || self.patch_jobs.has_work()
            || self.patch_picker_ticket(Role::Files).is_some()
            || self.patch_picker_ticket(GAME).is_some()
            || self.network.blocks_switch()
            || self.sync.busy()
        {
            return Some("请先处理文件选择、文件操作或网络请求");
        }
        if self.archives.blocks_switch()
            || self.transfers.blocks_switch()
            || self.repair.blocks_switch()
        {
            return Some("请先处理存档、跨盘或修复任务");
        }
        if self.steam_list.blocks_switch() {
            return Some("请先处理 Steam 清单编辑或同步任务");
        }
        if self.pages.management_editor.is_some()
            || self.layouts.has_draft()
            || self.pages.proxy.has_draft()
            || !self.pages.pairing.is_empty()
            || !self.pages.busy.is_empty()
            || !self.pages.quick_toggles.is_empty()
        {
            return Some("请先完成编辑、配对或设置操作");
        }
        None
    }

    pub(super) fn open_core_switch(&mut self) -> Result<()> {
        if self.frontend_relogin_required() {
            self.switching.link = None;
            self.inform("下次进入 wDeck 生效");
            return Ok(());
        }
        let (Some(origin), Some(target)) = (
            Origin::current(self),
            self.frontend_pending().map(str::to_owned),
        ) else {
            return Ok(());
        };
        if self.switching.review.is_some()
            || self.switching.job.is_some()
            || !matches!(
                self.pages.view_ref(UPDATES),
                Some(View::Updates(Screen::Hub | Screen::Frontend))
            )
        {
            self.inform("正在核对上一项请求，请稍后重试");
            return Ok(());
        }
        self.switching.link = None;
        self.new_review(origin, target);
        if let Err(error) = self.push(UPDATES, View::Updates(Screen::SwitchCore)) {
            self.switching.review = None;
            return Err(error);
        }
        Ok(())
    }

    fn current_review_plan(&self) -> Plan {
        let mut plan = self.switch_plan();
        if let Some(reason) = self.switch_blocker(false) {
            plan.blockers.push(reason.into());
        }
        if !fits(&plan) {
            plan = Plan {
                entries: vec![],
                blockers: vec![LIMIT.into()],
            };
        }
        plan
    }

    fn new_review(&mut self, origin: Origin, target: String) {
        let plan = self.current_review_plan();
        let can_probe = plan.blockers.is_empty();
        self.switching.review = Some(Review {
            origin,
            target,
            id: self.pages.next(),
            plan,
            downloads: self.download_review(),
            proof: None,
            phase: Phase::Inspect,
            completed: Vec::new(),
            status: if can_probe {
                "正在核对安装版本、座席和应用".into()
            } else {
                String::new()
            },
        });
        if can_probe {
            self.check_switch();
        }
    }

    // No lock is held between the initial review and the user's decision.
    // The runtime observation and the trusted supervisor check run off-thread.
    fn check_switch(&mut self) {
        let review = self.switching.review.as_ref().unwrap();
        let plan = if review.phase == Phase::FinalCheck {
            Plan::default()
        } else {
            review.plan.clone()
        };
        let Ok(activity) = self.probe_switch_activity(&plan) else {
            self.fail_switch("无法提交应用核验");
            return;
        };
        if self.switch_apps().is_err() {
            self.fail_switch("无法安全保留所有桌面应用，请先处理部分应用");
            return;
        }
        let paths = self.paths.clone();
        self.switch_job(move |channel| {
            if update_guard::check().is_err() {
                return Outcome::Failed("请先确认系统更新已结束");
            }
            let proof = match channel.preflight(&paths) {
                Ok(proof) => proof,
                Err(error) => {
                    return Outcome::Failed(
                        error
                            .downcast_ref::<&'static str>()
                            .copied()
                            .unwrap_or(REFUSED),
                    )
                }
            };
            match activity.recv_timeout(Duration::from_secs(12)) {
                Ok(Ok(())) => Outcome::Checked(Box::new(proof)),
                Ok(Err(reason)) => Outcome::Failed(reason),
                Err(_) => Outcome::Failed("未能及时核实应用状态"),
            }
        });
    }

    fn switch_job(&mut self, run: impl FnOnce(Arc<Channel>) -> Outcome + Send + 'static) {
        let id = self.switching.review.as_ref().unwrap().id;
        let Some(channel) = self.switching.channel.clone() else {
            return self.fail_switch(REFUSED);
        };
        let (tx, rx) = bounded(1);
        if self.switching.job.is_some()
            || thread::Builder::new()
                .name("core-switch".into())
                .spawn(move || {
                    let _ = tx.send((id, run(channel)));
                })
                .is_err()
        {
            return self.fail_switch("无法启动切换检查");
        }
        self.switching.job = Some(rx);
    }

    fn fail_switch(&mut self, reason: &'static str) {
        self.cancel_switch_close(reason);
        if let Some(review) = &mut self.switching.review {
            // Keep the complete list visible with a disabled confirmation
            // when the side-effect-free checks encounter a blocker.
            if review.phase != Phase::Inspect {
                review.phase = Phase::Failed;
            }
            review.status = reason.into();
            review.proof = None;
        }
    }

    pub(super) fn confirm_core_switch(&mut self) -> Result<()> {
        let Some(review) = self.switching.review.as_ref() else {
            return Ok(());
        };
        if review.phase != Phase::Ready
            || !review.origin.live(self)
            || self
                .pages
                .permits
                .get(&UPDATES)
                .is_none_or(|p| p.original != review.id)
            || self.frontend_pending() != Some(&review.target)
            || review.proof.is_none()
            || !review.plan.blockers.is_empty()
        {
            return Ok(());
        }
        if self.switch_blocker(false).is_some()
            || self.switch_plan() != review.plan
            || self.download_review() != review.downloads
        {
            self.new_review(review.origin.clone(), review.target.clone());
        } else if let Err(reason) = self.freeze_downloads() {
            self.fail_switch(reason);
        } else {
            let review = self.switching.review.as_mut().unwrap();
            review.phase = Phase::Confirmed;
            review.status = "正在复核本次切换授权".into();
            self.check_switch();
        }
        self.render_page(UPDATES)
    }

    pub(super) fn dismiss_core_switch(&mut self) -> Result<()> {
        if self
            .switching
            .review
            .as_ref()
            .is_some_and(|r| r.phase.sealed())
        {
            return Ok(());
        }
        if let Some(review) = self.switching.review.take() {
            self.cancel_switch_close(CANCELLED);
            if review.phase.exclusive() {
                self.inform(CANCELLED);
            }
        }
        self.pop(UPDATES)
    }

    /// Drop authority in the same actor turn as focus loss. A later replay
    /// of the management instance cannot resume the old confirmation.
    pub(crate) fn revoke_stale_switch(&mut self) -> Result<()> {
        if let Some((origin, view)) = &self.switching.install_page {
            if !origin.live(self)
                || self.pages.view_ref(UPDATES) != Some(view)
                || !self.updater.frontend.installing()
            {
                self.switching.install_page = None;
            }
        }
        let Some(review) = self.switching.review.as_ref() else {
            return Ok(());
        };
        if matches!(review.phase, Phase::Draining(_) | Phase::Closing)
            && self.frontend_pending() != Some(&review.target)
        {
            self.fail_switch(CHANGED);
            return self.render_page(UPDATES);
        }
        if review.phase == Phase::Closing {
            if let Some(reason) = self.switch_blocker(true) {
                self.fail_switch(reason);
                return self.render_page(UPDATES);
            }
        }
        if review.phase.sealed()
            || review.origin.live(self)
                && self.pages.view_ref(UPDATES) == Some(&View::Updates(Screen::SwitchCore))
        {
            return Ok(());
        }
        let review = self.switching.review.take().unwrap();
        self.cancel_switch_close(CHANGED);
        if review.phase.exclusive() {
            self.local_banner("切换已中止", CHANGED);
        }
        if self.pages.management_task(UPDATES) == Some(&review.origin.task)
            && self.pages.view_ref(UPDATES) == Some(&View::Updates(Screen::SwitchCore))
        {
            self.pop(UPDATES)?;
        }
        Ok(())
    }

    fn checked_switch(&mut self, proof: Proof) {
        let review = self.switching.review.as_ref().unwrap();
        let closing = review.phase == Phase::FinalCheck;
        if self.updater.frontend.library_identity() != Some(proof.library)
            || Some(proof.from.tag.as_str()) != self.updater.frontend.running()
            || proof.target.tag != review.target
            || self.frontend_pending() != Some(&review.target)
            || review
                .proof
                .as_ref()
                .is_some_and(|expected| *expected != proof)
            || self.switch_blocker(false).is_some()
        {
            self.fail_switch(CHANGED);
            return;
        }
        let live = self.switch_plan();
        if closing {
            if live != Plan::default() || !self.downloads.drained() {
                return self.fail_switch(CHANGED);
            }
            let id = review.id;
            let Some(lock) = self
                .switching
                .lock
                .as_ref()
                .and_then(|f| f.try_clone().ok())
            else {
                return self.fail_switch(REFUSED);
            };
            let Ok(apps) = self.switch_apps() else {
                return self.fail_switch("无法安全保留桌面应用");
            };
            let paths = self.paths.clone();
            let review = self.switching.review.as_mut().unwrap();
            review.phase = Phase::Arming;
            review.status = "正在移交核心，请稍候".into();
            self.switch_job(move |channel| {
                // The supervisor grants 25 seconds from *after* its checks.
                // Start our shorter clock before the RPC, reserving time for
                // client retirement, device cleanup and the final commit.
                let deadline = Instant::now() + Duration::from_secs(15);
                if channel.arm(&paths, &lock, &proof, id, apps).is_ok() {
                    Outcome::Armed(deadline)
                } else {
                    let _ = channel.abort();
                    Outcome::Failed(REFUSED)
                }
            });
        } else if live != review.plan || self.download_review() != review.downloads {
            self.new_review(review.origin.clone(), review.target.clone());
        } else if review.phase == Phase::Inspect {
            let review = self.switching.review.as_mut().unwrap();
            review.phase = Phase::Ready;
            review.proof = Some(proof);
            review.status.clear();
        } else if review.phase == Phase::Confirmed {
            self.pause_for_exit();
            let review = self.switching.review.as_mut().unwrap();
            review.phase = Phase::Draining(Instant::now() + Duration::from_secs(20));
            review.status = "正在暂停下载并保存进度".into();
        }
    }

    pub(crate) fn owns_core_exit(&self, id: u64) -> bool {
        self.switching
            .review
            .as_ref()
            .is_some_and(|review| review.id == id && matches!(review.phase, Phase::Armed(_)))
    }

    pub(crate) fn may_switch_core(&self) -> bool {
        self.switching.review.as_ref().is_some_and(|review| {
            matches!(review.phase, Phase::Armed(deadline) if Instant::now() < deadline)
                && review.origin.live(self)
                && self.pages.view_ref(UPDATES) == Some(&View::Updates(Screen::SwitchCore))
                && self.frontend_pending() == Some(&review.target)
                && review.proof.is_some()
        }) && self.downloads.drained()
            && self.switch_blocker(false).is_none()
            && self.switch_plan() == Plan::default()
    }

    pub(crate) fn reject_core_exit(&mut self) -> Result<()> {
        self.control.leaving = None;
        self.fail_switch(CHANGED);
        self.switch_job(|channel| {
            let _ = channel.abort();
            Outcome::Aborted
        });
        self.render_page(UPDATES)
    }

    fn switch_result(&mut self, outcome: Outcome) -> Result<()> {
        match outcome {
            Outcome::Checked(proof) => self.checked_switch(*proof),
            Outcome::Failed(reason) => self.fail_switch(reason),
            Outcome::Aborted => return Ok(()),
            Outcome::Armed(deadline) => {
                let review = self.switching.review.as_mut().unwrap();
                review.phase = Phase::Armed(deadline);
                let id = review.id;
                let seat = review.origin.seat.clone();
                if !self.may_switch_core()
                    || !self.control.request_exit(
                        UPDATES,
                        SystemAction::SwitchCore(id),
                        seat,
                        |request| self.workers.queue(request),
                    )
                {
                    return self.reject_core_exit();
                }
            }
        }
        self.render_page(UPDATES)
    }

    fn advance_closing(&mut self) -> Result<()> {
        if let Some(reason) = self.switch_blocker(true) {
            self.fail_switch(reason);
        } else {
            let progress = self.advance_switch_close();
            let review = self.switching.review.as_mut().unwrap();
            match progress {
                Ok(Progress::Working {
                    current,
                    stage,
                    completed,
                }) => {
                    let status = format!("{stage} · {current}");
                    if review.status == status && review.completed == completed {
                        return Ok(());
                    }
                    review.status = status;
                    review.completed = completed;
                }
                Ok(Progress::Failed { reason, completed }) => {
                    review.completed = completed;
                    self.fail_switch(reason);
                }
                Ok(Progress::Complete { completed }) => {
                    review.completed = completed;
                    review.phase = Phase::FinalCheck;
                    review.status = "正在核对关闭结果和目标版本".into();
                    self.check_switch();
                }
                _ => self.fail_switch("应用关闭未完成"),
            }
        }
        self.render_page(UPDATES)
    }

    pub(crate) fn switch_tick(&mut self) -> Result<()> {
        if let Some(ack) = &self.switching.activation_ack {
            match ack.try_recv() {
                Err(crossbeam_channel::TryRecvError::Empty) => return Ok(()),
                Ok(Ok(true)) => {}
                // Only an authenticated, positive readback can replace a
                // lost acknowledgement. It does not restore the old channel.
                Ok(Ok(false)) => self.switching.channel = None,
                _ => anyhow::bail!("unconfirmed core activation"),
            }
            self.switching.activating = false;
            self.switching.activation_ack = None;
            self.resume_uninstalls()?;
        }
        if let Some((task, epoch)) = &self.switching.link {
            if self.focus.epoch != *epoch || self.pages.management_task(UPDATES) != Some(task) {
                self.switching.link = None;
            } else if self.focus.confirmed && self.monitor.frame.is_none() {
                self.switching.link = None;
                if self.pages.view_ref(UPDATES) == Some(&View::Updates(Screen::Frontend)) {
                    self.open_core_switch()?;
                }
            }
        }
        self.revoke_stale_switch()?;
        if let Some(rx) = &self.switching.job {
            let result = match rx.try_recv() {
                Err(crossbeam_channel::TryRecvError::Empty) => return Ok(()),
                Err(_) => self
                    .switching
                    .review
                    .as_ref()
                    .map(|r| (r.id, Outcome::Failed(REFUSED))),
                Ok(outcome) => Some(outcome),
            };
            self.switching.job = None;
            if let Some((id, outcome)) = result {
                if self.switching.review.as_ref().is_some_and(|r| r.id == id) {
                    return self.switch_result(outcome);
                }
            }
        }
        let Some(review) = self.switching.review.as_ref() else {
            return Ok(());
        };
        match review.phase {
            Phase::Armed(deadline) if Instant::now() >= deadline => self.reject_core_exit(),
            Phase::Draining(deadline) => {
                if self.switch_blocker(false).is_some() || self.switch_plan() != review.plan {
                    self.fail_switch(CHANGED);
                } else if !self.downloads.drained() {
                    if Instant::now() < deadline {
                        return Ok(());
                    }
                    self.fail_switch("下载进度尚未保存，请检查下载管理");
                } else if self.start_switch_close(review.plan.clone()).is_err() {
                    self.fail_switch(CHANGED);
                } else {
                    let review = self.switching.review.as_mut().unwrap();
                    review.phase = Phase::Closing;
                    review.status = "正在核对应用".into();
                }
                self.render_page(UPDATES)
            }
            Phase::Closing => self.advance_closing(),
            Phase::Ready | Phase::Inspect
                if self.switching.job.is_none()
                    && (self.current_review_plan() != review.plan
                        || self.download_review() != review.downloads) =>
            {
                self.new_review(review.origin.clone(), review.target.clone());
                self.render_page(UPDATES)
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::Start;
    use std::io::{Read, Write};
    use std::os::unix::fs::MetadataExt;
    use wdeck_launcher::ProcessIdentity;

    fn review(plan: Plan) -> Review {
        Review {
            origin: Origin {
                task: "updates".into(),
                client: 11,
                epoch: 7,
                seat: crate::scene::SeatEvidence::new(false).power_seat().unwrap(),
            },
            id: 91,
            target: "B".into(),
            plan,
            downloads: Default::default(),
            proof: None,
            phase: Phase::Ready,
            status: String::new(),
            completed: vec![],
        }
    }

    #[test]
    fn empty_blocked_and_oversize_plans_cannot_hide_a_destructive_action() {
        let mut r = review(Plan::default());
        let page = review_page(&r);
        assert_eq!(page.cursor, "cancel");
        assert_eq!(page.field("cancel").unwrap().label, "稍后");
        assert_eq!(page.field("yes").unwrap().label, "立即切换");
        assert!(page.field("switch.empty").is_some());
        assert!(page.accepts(r.id, "yes", ""));
        r.plan.blockers.push("未知应用".into());
        let page = review_page(&r);
        assert!(page.field("switch.empty").is_none());
        assert!(!page.accepts(r.id, "yes", ""));
        r.plan.blockers.push("x".repeat(EVENT_LIMIT / 6));
        let page = review_page(&r);
        assert!(page.field("switch.limit").is_some());
        assert!(!page.accepts(r.id, "yes", ""));
        assert!(serde_json::to_vec(&page).unwrap().len() < EVENT_LIMIT);
        r.phase = Phase::Arming;
        let page = review_page(&r);
        assert!(page.field("cancel").is_none() && page.field("yes").is_none());
    }

    fn answer(
        core: &mut Core,
        requests: &Receiver<Start>,
        peer: &mut fs::File,
        binding: &str,
    ) -> Result<()> {
        ensure!(
            core.switching.job.is_some(),
            "no probe for {binding}: {:?}, {:?}, {:?}",
            core.pages.view(UPDATES),
            core.switch_blocker(false),
            core.switching
                .review
                .as_ref()
                .map(|r| (&r.plan.blockers, &r.status))
        );
        let Start::SwitchProbe {
            reply,
            permit: None,
            ..
        } = requests.recv_timeout(Duration::from_secs(2))?
        else {
            anyhow::bail!("unexpected application command")
        };
        let _ = reply.try_send(Ok(()));
        let mut packet = [0; 4096];
        use std::os::fd::AsRawFd;
        let mut poll = libc::pollfd {
            fd: peer.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        ensure!(
            unsafe { libc::poll(&mut poll, 1, 5000) } == 1,
            "missing preflight"
        );
        let size = peer.read(&mut packet)?;
        let query: serde_json::Value = serde_json::from_slice(&packet[..size])?;
        assert_eq!(query["method"], "preflight");
        let library = core.paths.data.join("library.sqlite").metadata()?;
        let response = serde_json::json!({
            "ok": true, "request": query["request"],
            "proof": {
                "source": {"tag":"A","tree":"a".repeat(64),"serial":1},
                "target": {"tag":"B","tree":"b".repeat(64),"serial":2},
                "binding":binding, "library":[library.dev(), library.ino()]
            }
        });
        peer.write_all(&serde_json::to_vec(&response)?)?;
        let until = Instant::now() + Duration::from_secs(4);
        while core.switching.job.is_some() {
            ensure!(Instant::now() < until, "check timeout");
            core.switch_tick()?;
            thread::sleep(Duration::from_millis(4));
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn stop_actor_switch_review_is_one_shot_and_bound_to_the_live_page() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let home = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(home.path())?, false, tx, updates)?;
        let game = super::super::disk_tests::publish(&mut core)?.id();
        let (tx, requests) = crossbeam_channel::unbounded();
        core.run.requests = tx;
        let mut paths = core.paths.clone();
        paths.bin = paths.home.join(".local/share/wdeck/releases/A/bin");
        core.updater.frontend.attach(&paths, true, 0);
        core.updater.frontend.status = Some(serde_json::from_value(serde_json::json!({
            "channel":"stable", "active":"A", "selected":"B"
        }))?);
        let (channel, fd) = handoff::fixture();
        let mut peer = fs::File::from(fd);
        core.switching.channel = Some(channel);
        core.ui.start(
            &core.paths.bin,
            UPDATES,
            &Theme::default(),
            &Status::default(),
        )?;
        core.open(Role::Home, Route::Updates)?;
        super::super::update_tests::present_updates(&mut core)?;
        core.monitor.sequence = 1;
        core.managed = true;
        for node in ["inputplumber:xb360", "inputplumber:keyboard"] {
            core.monitor.controller_nodes.insert(node.into(), 1);
        }
        let run = uuid::Uuid::new_v4();
        core.tasks.stoppable.insert(game.clone(), run);
        core.tasks.groups.insert(
            game.clone(),
            vec![ProcessIdentity {
                pid: 17,
                start_ticks: 42,
            }],
        );
        core.tasks.groups.insert(
            "app:browser".into(),
            vec![ProcessIdentity {
                pid: 18,
                start_ticks: 43,
            }],
        );
        assert!(core.frontend_available() && core.busy());
        assert_eq!(core.frontend_pending(), Some("B"));
        // A new status can invalidate a pending link after installation.
        core.remember_install_page();
        core.schedule_switch_link();
        assert!(core.switching.link.is_some());
        core.updater
            .frontend
            .status
            .as_mut()
            .unwrap()
            .relogin_required = Some(true);
        assert!(!core.offer_installed_switch()?);
        core.open_core_switch()?;
        assert!(core.switching.link.is_none());
        assert!(core.switching.review.is_none() && requests.is_empty());
        core.schedule_switch_link();
        assert!(core.switching.link.is_none());
        core.updater
            .frontend
            .status
            .as_mut()
            .unwrap()
            .relogin_required = None;
        assert!(!core.offer_installed_switch()?);
        core.remember_install_page();
        core.monitor.install_pending = true;
        assert!(core.offer_installed_switch()?);
        assert!(!core.offer_installed_switch()?);
        assert!(core.switching.job.is_none());
        assert!(
            core.pages.permits[&UPDATES]
                .wire
                .field("yes")
                .unwrap()
                .disabled
        );
        core.monitor.install_pending = false;
        core.switch_tick()?;
        answer(&mut core, &requests, &mut peer, "one")?;
        let first = &core.pages.permits[&UPDATES].wire;
        assert_eq!(first.cursor, "cancel");
        let yes = first.field("yes").unwrap();
        assert_eq!(yes.label, "停止游戏并切换");
        assert_eq!(yes.footer.unwrap().emphasis, Emphasis::Danger);
        assert!(!yes.disabled);
        assert!(first
            .field("switch.entry.0")
            .unwrap()
            .detail
            .contains("未保存"));
        assert!(first.field("switch.entry.1").is_none());
        let old = first.revision;
        let entry = core.switch_plan().entries.remove(0);
        let many = review_page(&review(Plan {
            entries: (1..=93)
                .map(|number| {
                    let mut item = entry.clone();
                    item.title = format!("示例游戏 {number}");
                    item
                })
                .collect(),
            blockers: vec![],
        }));
        assert!(many.field("switch.entry.92").is_some());
        if let Some(path) = std::env::var_os("WD_SWITCH_REVIEW_FIXTURE") {
            fs::write(path, serde_json::to_vec(&many)?)?;
        }
        assert_eq!(many.cursor, "cancel");
        core.field(UPDATES, old, "cancel", String::new())?;
        core.field(UPDATES, old, "yes", String::new())?;
        assert!(requests.is_empty() && !core.switching.exclusive());
        // Leaving the original page invalidates automatic presentation.
        core.remember_install_page();
        core.push(UPDATES, View::Updates(Screen::Frontend))?;
        assert!(!core.offer_installed_switch()?);
        assert!(core.switching.review.is_none());
        core.enter_updates(crate::updater::Destination::Frontend)?;
        core.switch_tick()?;
        answer(&mut core, &requests, &mut peer, "two")?;
        let current = core.pages.permits[&UPDATES].wire.revision;
        assert_ne!(old, current);
        core.field(UPDATES, old, "yes", String::new())?;
        assert!(requests.is_empty());
        core.field(UPDATES, current, "yes", String::new())?;
        core.field(UPDATES, current, "yes", String::new())?;
        assert!(core.switching.exclusive() && !core.admit_task());
        answer(&mut core, &requests, &mut peer, "replaced")?;
        assert!(!core.switching.exclusive() && requests.is_empty());
        assert_eq!(core.switching.review.as_ref().unwrap().status, CHANGED);
        core.back(UPDATES)?;
        assert_eq!(
            core.pages.view(UPDATES),
            Some(View::Updates(Screen::Frontend))
        );
        core.pop(UPDATES)?;
        core.open_core_switch()?;
        answer(&mut core, &requests, &mut peer, "three")?;
        core.tasks.stoppable.insert(game, uuid::Uuid::new_v4());
        let rev = core.pages.permits[&UPDATES].wire.revision;
        core.field(UPDATES, rev, "yes", String::new())?;
        answer(&mut core, &requests, &mut peer, "four")?;
        assert_eq!(core.pages.permits[&UPDATES].wire.cursor, "cancel");
        assert!(!core.switching.exclusive() && requests.is_empty());
        core.download_tick()?;
        assert!(!core.downloads.closing);
        // The same app list does not grant an attempt added behind the page.
        let old = core.pages.permits[&UPDATES].wire.revision;
        core.downloads.live = true;
        let task = core.downloads.add(
            &core.db,
            "https://example.invalid/game.zip?key=transient",
            "",
            wdeck_storage::downloads::Destination::select(&core.paths.home)?,
            false,
        )?;
        core.field(UPDATES, old, "yes", String::new())?;
        assert!(!core.switching.exclusive() && core.downloads.get(task).unwrap().live());
        answer(&mut core, &requests, &mut peer, "five")?;
        let current = &core.pages.permits[&UPDATES].wire;
        assert!(current
            .field("exit.download.0")
            .unwrap()
            .detail
            .contains("临时链接"));
        assert!(!serde_json::to_string(current)?.contains("transient"));
        let grant = current.revision;
        core.field(UPDATES, grant, "yes", String::new())?;
        answer(&mut core, &requests, &mut peer, "five")?;
        assert!(matches!(
            core.switching.review.as_ref().unwrap().phase,
            Phase::Draining(_)
        ));
        assert!(core.downloads.drained() && !core.admit_task() && requests.is_empty());
        core.focus.retire_input();
        core.revoke_stale_switch()?;
        assert!(core.switching.review.is_none() && requests.is_empty());
        assert_eq!(core.pages.view(UPDATES), Some(View::Updates(Screen::Hub)));
        // A stale system worker reply cannot consume a later ordinary exit.
        core.control.leaving = Some(Role::Home);
        core.work(crate::workers::Update::System {
            action: SystemAction::SwitchCore(old),
            seat: core.monitor.seat.power_seat().unwrap(),
            result: Ok(()),
        })?;
        assert_eq!(core.control.leaving.take(), Some(Role::Home));
        assert!(!core.done);
        core.switching.activating = true;
        let (ack, receiver) = bounded(1);
        core.switching.activation_ack = Some(receiver);
        ack.send(Err(anyhow::anyhow!("activation refused")))
            .unwrap();
        assert!(core.switch_tick().is_err());
        assert!(core.switching.blocks_commands() && !core.admit_task());
        let (ack, receiver) = bounded(1);
        core.switching.activation_ack = Some(receiver);
        ack.send(Ok(false)).unwrap();
        core.switch_tick()?;
        assert!(!core.switching.blocks_commands() && !core.switching.supported());
        Ok(())
    }
}
