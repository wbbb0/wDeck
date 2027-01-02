//! The switcher and notification reader navigate the same session-owned state.
//! Status never confers window ownership or permission to signal a process.
use super::*;
use crate::{focus::Target, pages::View};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Launch(&'static str),
    Player(&'static str),
}
impl Failure {
    fn label(self) -> &'static str {
        match self {
            Self::Launch(_) => "启动未完成",
            Self::Player(_) => "存档检查未完成",
        }
    }
    fn message(self) -> &'static str {
        match self {
            Self::Launch(reason) | Self::Player(reason) => reason,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    Preparing,
    Waiting,
    Running,
    Closing,
    Ending,
    Player,
    Failed(Failure),
    Finished,
}
impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::Preparing => "准备启动",
            Self::Waiting => "等待窗口",
            Self::Running => "运行中",
            Self::Closing => "已请求退出",
            Self::Ending => "正在结束",
            Self::Player => "检查存档位置",
            Self::Failed(reason) => reason.label(),
            Self::Finished => "任务已结束",
        }
    }
    fn detail(self) -> &'static str {
        match self {
            Self::Preparing => "正在准备启动环境，请稍候",
            Self::Waiting => "还没有可切换的窗口。可以返回主页，窗口就绪后再切换。",
            Self::Running => "窗口已就绪",
            Self::Ending => "正在等待游戏进程结束",
            Self::Closing => "应用尚未退出。如有保存提示，请切回应用处理。",
            Self::Player => "完成后可以再次启动",
            Self::Failed(reason) => reason.message(),
            Self::Finished => "可以返回主页",
        }
    }
}

const CLOSE_TIMEOUT: Duration = Duration::from_secs(12);

struct WindowExit {
    identity: tasks::WindowIdentity,
    life: u64,
    attached: bool,
    ticket: platform::CheckedClose,
}

impl Drop for WindowExit {
    fn drop(&mut self) {
        self.ticket.cancel();
    }
}

enum ExitScope {
    Task,
    Window(WindowExit),
    Game(uuid::Uuid),
}
struct ExitRequest {
    deadline: Instant,
    scope: ExitScope,
}
#[derive(Default)]
pub(super) struct History {
    // Bounded session history. A failed task is not a live process.
    issues: VecDeque<(String, Failure)>,
    closing: HashMap<String, ExitRequest>,
    attempts_failed: u32,
}
impl History {
    fn failure(&self, id: &str) -> Option<Failure> {
        self.issues
            .iter()
            .find_map(|(key, reason)| (key == id).then_some(*reason))
    }
    pub(super) fn len(&self) -> u32 {
        self.attempts_failed
    }
    pub(super) fn dismiss(&mut self, id: &str) -> bool {
        let n = self.issues.len();
        self.issues.retain(|(key, _)| key != id);
        self.issues.len() != n
    }
    pub(super) fn begin(&mut self, id: &str) {
        self.dismiss(id);
        self.clear_exit(id);
    }
    pub(super) fn mark_closing(&self, cards: &mut [Card]) {
        for card in cards {
            if self.closing.contains_key(&card.id) {
                card.ending = self.ending(&card.id);
                card.subtitle = if card.ending {
                    "正在结束"
                } else {
                    Stage::Closing.label()
                }
                .into();
                card.close = None;
                card.pause_run = None;
                card.windows = None;
            }
        }
    }
    pub(super) fn closing(&self, id: &str) -> bool {
        self.closing.contains_key(id)
    }
    pub(super) fn ending(&self, id: &str) -> bool {
        self.closing
            .get(id)
            .is_some_and(|r| matches!(r.scope, ExitScope::Game(_)))
    }
    pub(super) fn ending_run(&self, id: &str, run: uuid::Uuid, deadline: Instant) -> bool {
        self.closing.get(id).is_some_and(|r| {
            matches!(r.scope, ExitScope::Game(current) if current == run) && r.deadline == deadline
        })
    }
    pub(super) fn end_game(&mut self, id: &str, run: uuid::Uuid, deadline: Instant) {
        self.closing.insert(
            id.into(),
            ExitRequest {
                deadline,
                scope: ExitScope::Game(run),
            },
        );
    }
    pub(super) fn clear_exit(&mut self, id: &str) {
        self.closing.remove(id);
    }
    pub(super) fn requested_exit(&mut self, id: &str) {
        // Steam reports a terminal outcome. Leave a short grace period for
        // its worker to deliver it before falling back to a UI timeout.
        let timeout = if id == "steam" {
            wdeck_launcher::STEAM_SHUTDOWN_TIMEOUT + Duration::from_secs(5)
        } else {
            CLOSE_TIMEOUT
        };
        self.closing.insert(
            id.into(),
            ExitRequest {
                deadline: Instant::now() + timeout,
                scope: ExitScope::Task,
            },
        );
    }
    pub(super) fn requested_window_exit(
        &mut self,
        id: &str,
        identity: tasks::WindowIdentity,
        life: u64,
        attached: bool,
    ) -> platform::CheckedClose {
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        let ticket = platform::CheckedClose::new(move || Instant::now() < deadline);
        self.closing.insert(
            id.into(),
            ExitRequest {
                deadline,
                scope: ExitScope::Window(WindowExit {
                    identity,
                    life,
                    attached,
                    ticket: ticket.clone(),
                }),
            },
        );
        ticket
    }
    pub(super) fn reject_window_exit(&mut self, ticket: &platform::CheckedClose) -> bool {
        let n = self.closing.len();
        self.closing
            .retain(|_, r| !matches!(&r.scope, ExitScope::Window(w) if w.ticket == *ticket));
        n != self.closing.len()
    }
    pub(super) fn closing_task(&self, id: &str) -> bool {
        self.closing
            .get(id)
            .is_some_and(|r| !matches!(r.scope, ExitScope::Window(_)))
    }

    // An explicit departure ends the focus constraint, not the WM_DELETE wait.
    pub(super) fn leave_window(&mut self, base: &Target) {
        if let Some(ExitRequest {
            scope: ExitScope::Window(w),
            ..
        }) = self.closing.get_mut(&base.task)
        {
            w.attached = false;
        }
    }
    pub(super) fn closing_parent(&self, base: &Target) -> bool {
        let Some(ExitRequest {
            deadline,
            scope: ExitScope::Window(w),
        }) = self.closing.get(&base.task)
        else {
            return false;
        };
        w.attached
            && base.role.is_none()
            && w.identity.window == base.window
            && Instant::now() < *deadline
    }
    pub(super) fn retain_window_exits(
        &mut self,
        keep: impl Fn(&str, tasks::WindowIdentity, u64) -> bool,
    ) {
        self.closing.retain(|task, request| match &request.scope {
            ExitScope::Window(w) => keep(task, w.identity, w.life),
            _ => true,
        });
    }
    fn record(&mut self, id: &str, failure: Failure) {
        self.attempts_failed = self.attempts_failed.saturating_add(1);
        self.dismiss(id);
        self.issues.push_front((id.into(), failure));
        self.issues.truncate(16);
    }
    pub(super) fn expire(&mut self) -> (bool, bool) {
        let now = Instant::now();
        let timed_out = self
            .closing
            .values()
            .any(|r| matches!(r.scope, ExitScope::Game(_)) && r.deadline <= now);
        (self.expire_at(now), timed_out)
    }
    pub(super) fn expire_at(&mut self, now: Instant) -> bool {
        let n = self.closing.len();
        self.closing.retain(|_, request| request.deadline > now);
        self.closing.len() != n
    }
    fn stage(&self, id: &str, present: bool, preparing: bool, window: bool, player: bool) -> Stage {
        if present {
            if self.ending(id) {
                Stage::Ending
            } else if self.closing.contains_key(id) {
                Stage::Closing
            } else if window {
                Stage::Running
            } else if preparing {
                Stage::Preparing
            } else {
                Stage::Waiting
            }
        } else if player {
            Stage::Player
        } else if let Some(reason) = self.failure(id) {
            Stage::Failed(reason)
        } else {
            Stage::Finished
        }
    }
}

impl Core {
    fn stage(&self, id: &str) -> Stage {
        let present = self.tasks.present(id);
        let preparing = present
            && self.pending_launch.contains_key(id)
            && !self.dispatched.contains(id)
            && !self
                .monitor
                .game_launches
                .get(id)
                .is_some_and(|launch| launch.started)
            && !self.tasks.nested.contains_key(id)
            && self.tasks.groups.get(id).is_some_and(Vec::is_empty);
        self.activity.stage(
            id,
            present,
            preparing,
            present && self.tasks.owned_window(id).is_some(),
            self.pending_player.contains_key(id),
        )
    }
    pub(super) fn task_identity(&self, id: &str) -> (String, String) {
        use tasks::Identity;
        match Identity::resolve(id, &self.games, &self.apps) {
            Identity::Steam => ("Steam".into(), self.steam_icon.clone().unwrap_or_default()),
            Identity::Desktop(app) => (app.title.clone(), app.icon.clone()),
            Identity::Game(game) => (game.install.name.clone(), game.install.art.cover.clone()),
            Identity::Unknown => ("应用".into(), String::new()),
        }
    }
    pub(super) fn background_exit(&self, id: &str) -> Option<tasks::BackgroundExit> {
        if self.activity.closing(id)
            || self.pause.awaiting_close(id)
            || (id == "steam" && self.steam_install_pending())
        {
            return None;
        }
        let exit = self
            .tasks
            .background_exit(id, &self.games, &self.pending_launch)?;
        if let tasks::BackgroundExit::Game(run) = exit {
            if self
                .pause
                .registered(id)
                .is_some_and(|current| current != run)
            {
                return None;
            }
        }
        Some(exit)
    }

    // Keep the switcher tied to real surfaces. A client in the tray or
    // a game that lost its window must still have a safe way to exit.
    pub(super) fn background_actions(&self, page: &mut Page) {
        let mut keys: Vec<_> = self.tasks.groups.keys().collect();
        keys.sort_unstable();
        for id in keys {
            if self.tasks.owned_window(id).is_some() {
                continue;
            }
            if let Some(exit) = self.background_exit(id) {
                let (name, _) = self.task_identity(id);
                let label = match exit {
                    tasks::BackgroundExit::Steam(_) => "退出 Steam".to_owned(),
                    tasks::BackgroundExit::Game(_) => format!("停止 {name}"),
                };
                page.push(Field::new(format!("stop:{id}"), label).action());
            }
        }
    }
    pub(super) fn confirm_background_exit(&mut self, role: Role, id: &str) -> Result<()> {
        let Some(exit) = self.background_exit(id) else {
            self.inform(if self.ending_task(id) {
                "正在停止游戏"
            } else if self.tasks.present(id) && id != "steam" {
                "无法单独停止此游戏，请在游戏内退出"
            } else {
                "任务已结束或发生变化"
            });
            return self.render_page(role);
        };
        self.push(role, View::BackgroundExit(id.into(), exit))
    }
    pub(super) fn background_page(&self, id: &str, exit: &tasks::BackgroundExit) -> Page {
        let available = self.background_exit(id).as_ref() == Some(exit);
        exit.action()
            .confirmation(&self.task_identity(id).0, available)
    }
    pub(super) fn background_action(
        &mut self,
        role: Role,
        id: &str,
        exit: &tasks::BackgroundExit,
        key: &str,
    ) -> Result<()> {
        if key == "task.confirm" && self.background_exit(id).as_ref() == Some(exit) {
            match exit {
                tasks::BackgroundExit::Steam(_) => self.shutdown_steam()?,
                tasks::BackgroundExit::Game(run) => self.stop_game_run(id, *run)?,
            }
        }
        self.pop(role)
    }
    pub(super) fn record_failure(&mut self, id: &str, failure: Failure) -> Result<()> {
        self.activity.record(id, failure);
        let (name, _) = self.task_identity(id);
        self.banner(Toast {
            id: id.into(),
            title: format!("{name} · {}", failure.label()),
            body: failure.message().into(),
            ..Default::default()
        });
        self.refresh_activity()
    }
    pub(super) fn player_complete(
        &mut self,
        id: &str,
        result: Result<(), &'static str>,
    ) -> Result<()> {
        if let Err(reason) = result {
            self.record_failure(id, Failure::Player(reason))?;
        }
        self.update_notices()
    }
    pub(super) fn openable_task(&self, id: &str) -> bool {
        updater::Destination::component(id, self.updater.armada_supported()).is_some()
            || self.transfer_notice(id).is_some()
            || self.sync_notice_game(id).is_some()
            || self.switchable_task(id)
            || self.tasks.present(id)
            || self.pending_player.contains_key(id)
            || self.activity.failure(id).is_some()
    }
    pub(super) fn visit_task(&mut self, id: &str) -> Result<()> {
        if let Some(game) = self.sync_notice_game(id) {
            return self.open_saves(&game);
        }
        if let Some(install) = self.transfer_notice(id) {
            return self.begin_transfer(install);
        }
        if let Some(target) = updater::Destination::component(id, self.updater.armada_supported()) {
            return self.open_updates(target);
        }
        if self.workflow.has_card(id) {
            return self.open_import_view(id, true);
        }
        if self.switchable_task(id) {
            return self.go(id);
        }
        if self.openable_task(id) {
            let origin = self
                .focus
                .base()
                .filter(|_| self.focus.confirmed)
                .map(|b| b.task.clone());
            return self.open_home_sheet(View::Activity(id.into()), origin);
        }
        self.update_notices()?;
        self.inform("该任务已经结束");
        Ok(())
    }
    pub(super) fn refresh_activity(&mut self) -> Result<()> {
        for role in [Role::Home, Role::Shell] {
            if matches!(
                self.pages.view(role),
                Some(View::Activity(_) | View::Power | View::BackgroundExit(_, _))
            ) {
                self.render_page(role)?;
            }
        }
        Ok(())
    }
    pub(super) fn activity_page(&self, id: &str) -> Page {
        let (name, art) = self.task_identity(id);
        let stage = self.stage(id);
        let mut page = Page::new(format!("task.{id}"), name).note(stage.label());
        page.art = art;
        page.push(Field::new("status", stage.detail()).readonly());
        if self.switchable_task(id) {
            page.push(Field::new("visit", "切换到窗口").action());
        } else if let Some(exit) = self.background_exit(id) {
            page.push(Field::new("stop", exit.action().label()).action());
        }
        let game = self.games.iter().find(|g| g.id() == id && !g.hidden);
        if let Stage::Failed(failure) = stage {
            let retry = matches!(failure, Failure::Launch(_))
                && (game.is_some()
                    || id == "steam"
                    || self
                        .apps
                        .iter()
                        .any(|a| Some(a.id.as_str()) == id.strip_prefix("app:")));
            if retry {
                page.push(Field::new("retry", "重新启动").action());
            }
            if let Some(game) = game {
                if matches!(failure, Failure::Player(_)) && game.steam.is_none() {
                    page.push(Field::new("saves", "存档管理").action());
                }
                page.push(Field::new("options", "游戏管理").action());
            }
        }
        page
    }
    pub(super) fn activity_action(&mut self, id: &str, action: &str) -> Result<()> {
        if action == "visit" && self.switchable_task(id) {
            self.pop(Role::Home)?;
            return self.go(id);
        }
        if action == "stop" {
            return self.confirm_background_exit(Role::Home, id);
        }
        if !matches!(self.stage(id), Stage::Failed(_)) {
            return self.refresh_activity();
        }
        match action {
            "saves" => self.game_action(id, GameAction::Saves),
            "options" => self.game_action(id, GameAction::Settings),
            "retry" if matches!(self.stage(id), Stage::Failed(Failure::Launch(_))) => {
                self.pop(Role::Home)?;
                if id == "steam" {
                    self.steam()
                } else if let Some(app) = id.strip_prefix("app:") {
                    self.application(app)
                } else {
                    self.game_action(id, GameAction::Play)
                }
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completing_a_window_close_preserves_task_and_run_waits() {
        let mut h = History::default();
        let win = tasks::WindowIdentity::from(&tasks::tests::window());
        h.requested_window_exit("desktop", win, 17, true);
        h.requested_exit("steam");
        let run = uuid::Uuid::new_v4();
        let deadline = Instant::now() + Duration::from_secs(8);
        h.end_game("game", run, deadline);
        h.retain_window_exits(|_, window, life| (window, life) != (win, 17));
        assert!(!h.closing("desktop"));
        assert!(h.closing("steam"));
        assert!(h.ending_run("game", run, deadline));
    }
    #[test]
    fn stale_close_rejections_cannot_release_a_later_request() {
        let mut h = History::default();
        let win = tasks::WindowIdentity::from(&tasks::tests::window());
        let old = h.requested_window_exit("desktop", win, 17, true);
        let new = h.requested_window_exit("desktop", win, 18, true);
        assert_eq!(old.result(), Some(false));
        assert!(!h.reject_window_exit(&old));
        assert!(h.closing("desktop"));
        assert!(h.reject_window_exit(&new));
        assert!(!h.closing("desktop"));
    }

    #[test]
    fn live_work_precedes_failures_and_retry_clears_history() {
        let mut h = History::default();
        h.record("a", Failure::Launch("缺少文件"));
        assert_eq!(h.stage("a", false, false, false, true), Stage::Player);
        assert_eq!(h.stage("a", true, true, false, false), Stage::Preparing);
        assert_eq!(
            h.stage("a", false, false, false, false),
            Stage::Failed(Failure::Launch("缺少文件"))
        );
        h.begin("a");
        assert_eq!(h.stage("a", true, false, false, false), Stage::Waiting);
        assert_eq!(h.stage("a", true, false, true, false), Stage::Running);
        h.requested_exit("a");
        assert_eq!(h.stage("a", true, false, true, false), Stage::Closing);
        h.clear_exit("a");
        assert_eq!(h.stage("a", true, false, true, false), Stage::Running);
        assert_eq!(h.stage("a", false, false, false, false), Stage::Finished);
    }
    #[test]
    fn ending_blocks_both_shortcuts_and_rejects_a_previous_run() {
        let mut h = History::default();
        let run = uuid::Uuid::new_v4();
        let deadline = Instant::now() + Duration::from_secs(8);
        h.end_game("game", run, deadline);
        let mut cards = [Card {
            id: "game".into(),
            close: Some(TaskClose::EndGame {
                run: run.to_string(),
            }),
            pause_run: Some(run.to_string()),
            ..Default::default()
        }];
        h.mark_closing(&mut cards);
        assert!(cards[0].ending && cards[0].close.is_none() && cards[0].pause_run.is_none());
        assert!(h.ending_run("game", run, deadline));
        h.end_game("game", run, deadline + Duration::from_millis(1));
        assert!(!h.ending_run("game", run, deadline));
        assert_eq!(h.stage("game", true, true, false, false), Stage::Ending);
        h.begin("game");
        h.end_game("game", uuid::Uuid::new_v4(), deadline);
        assert!(!h.ending_run("game", run, deadline));
        assert!(h.expire_at(Instant::now() + Duration::from_secs(9)));
        assert!(!h.closing("game"));
    }

    #[test]
    fn steam_exit_stays_pending_until_a_reply_or_the_worker_deadline() {
        let mut h = History::default();
        h.requested_exit("steam");
        h.requested_exit("other");
        let start = Instant::now();
        assert!(h.expire_at(start + Duration::from_secs(14)));
        assert_eq!(h.stage("other", true, false, true, false), Stage::Running);
        assert_eq!(h.stage("steam", true, false, true, false), Stage::Closing);
        assert!(!h.expire_at(start + wdeck_launcher::STEAM_SHUTDOWN_TIMEOUT));
        assert!(
            h.expire_at(start + wdeck_launcher::STEAM_SHUTDOWN_TIMEOUT + Duration::from_secs(6))
        );
        h.requested_exit("steam");
        h.clear_exit("steam");
        assert_eq!(h.stage("steam", true, false, true, false), Stage::Running);
    }
    #[test]
    fn activity_only_decorates_live_cards_and_never_creates_history_entries() {
        let mut h = History::default();
        h.record("failed", Failure::Launch("未能启动"));
        h.record("player", Failure::Player("存档检查未完成"));
        h.requested_exit("missing");
        let mut cards = [Card {
            id: "running".into(),
            close: Some(TaskClose::Steam),
            ..Default::default()
        }];
        let before = cards.clone();
        h.mark_closing(&mut cards);
        assert_eq!(cards, before);
        h.requested_exit("running");
        h.mark_closing(&mut cards);
        assert!(cards[0].close.is_none());
        assert_eq!(cards[0].subtitle, Stage::Closing.label());
    }
    #[test]
    fn history_is_bounded_and_superseded_by_one_failure_per_installation() {
        let mut h = History::default();
        for i in 0..40 {
            h.record(&i.to_string(), Failure::Launch("无窗口"));
        }
        h.record("39", Failure::Player("不可用"));
        assert!(h.failure("0").is_none());
        assert_eq!(h.issues.len(), 16);
        assert_eq!(h.failure("39"), Some(Failure::Player("不可用")));
        assert!(h.dismiss("39"));
        assert!(!h.dismiss("39"));
        assert_eq!(h.len(), 41);
    }
}
