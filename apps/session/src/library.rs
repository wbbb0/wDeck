use super::*;
use crate::pages::View;
use run::{Start, Update};
use wdeck_workflow::Outcome;

pub(super) mod intent;
mod tiles;
use intent::{LaunchIntent, Step};

pub(super) fn same_published_root(
    game: &db::Record,
    publication: &wdeck_storage::Published,
) -> bool {
    game.steam.is_none()
        && game.install.id == publication.job_id
        && game.install.position_version == 0
        && game.install.root == publication.path
        && game.install.origin.as_ref() == Some(&publication.origin)
}

/// Do not let an early Play arrive at the launcher without a version pin.
/// Existing pins remain authoritative even while the catalog is refreshing.
pub(super) fn pin_for_launch(
    record: &mut db::Record,
    current: Option<&wdeck_launcher::RuntimeFingerprint>,
) -> Option<bool> {
    if record.steam.is_some()
        || record.install.runner != Runner::Proton
        || record.options.runtime.is_some()
    {
        return Some(false);
    }
    record.options.runtime = Some(current?.clone());
    Some(true)
}

pub(super) enum CloseRequest {
    Window {
        life: u64,
        task: String,
        window: u32,
        pid: u32,
        start_time: u64,
    },
    Nested {
        task: String,
        run: uuid::Uuid,
    },
}

pub(super) fn protected_roots(
    paths: &Paths,
    games: &[db::Record],
    steam_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let mut roots = steam_roots.to_vec();
    roots.extend([
        paths.data.clone(),
        paths.runtime.clone(),
        paths.home.join(".local/share/Steam"),
        paths.home.join(".local/share/wdeck"),
        paths.home.join(".local/share/wdeck-diagnostics/wdeck"),
        paths.home.join(".steam"),
    ]);
    roots.extend(games.iter().map(|r| r.install.root.clone()));
    roots
}

/// Only automatic launch waits for a stable window. Manual task switching
/// stays immediate. Wine and Steam often create a throwaway window first.
#[derive(Default)]
pub(super) struct LaunchGate {
    source: Option<scene::shortcuts::Origin>,
    candidate: Option<(focus::Target, Instant)>,
    attempts: u8,
}
#[derive(Debug, PartialEq, Eq)]
enum LaunchDecision {
    Wait,
    Focus,
    Notify,
}
impl LaunchGate {
    fn observe(&mut self, target: Option<focus::Target>, now: Instant) -> LaunchDecision {
        let Some(target) = target else {
            self.candidate = None;
            return LaunchDecision::Wait;
        };
        if self.attempts >= 3 {
            return LaunchDecision::Notify;
        }
        if let Some((prev, deadline)) = &self.candidate {
            if prev == &target {
                if now < *deadline {
                    return LaunchDecision::Wait;
                }
                return LaunchDecision::Focus;
            }
        }
        let deadline = now + Duration::from_millis(100);
        self.candidate = Some((target, deadline));
        LaunchDecision::Wait
    }
    fn ready(&self, target: Option<&focus::Target>, now: Instant) -> bool {
        self.candidate
            .as_ref()
            .is_some_and(|(candidate, deadline)| Some(candidate) == target && *deadline <= now)
    }

    fn next_check(&self, now: Instant) -> Option<Instant> {
        self.candidate
            .as_ref()
            .map(|(_, deadline)| *deadline)
            .filter(|deadline| *deadline > now)
    }

    pub(super) fn failed(&mut self, target: &focus::Target) {
        if self.candidate.as_ref().is_some_and(|(t, _)| t == target) {
            self.attempts = self.attempts.saturating_add(1);
            self.candidate = None;
        }
    }
}

#[derive(Default)]
pub(super) struct GameLaunch {
    gate: LaunchGate,
    pub(super) started: bool,
    steam: Option<SteamLaunch>,
}

struct SteamLaunch {
    existing_windows: HashMap<tasks::WindowIdentity, bool>,
    prompt_seen: bool,
}

impl SteamLaunch {
    fn new(tasks: &Tasks) -> Self {
        Self {
            existing_windows: tasks
                .windows
                .iter()
                .filter(|w| w.mapped && tasks.owner(w) == Some("steam"))
                .map(|w| (tasks::WindowIdentity::from(w), w.dialog()))
                .collect(),
            prompt_seen: false,
        }
    }

    fn pending_dialog(&self, tasks: &Tasks, waiting: bool, dispatched: bool) -> Option<u32> {
        // Suppress repeat notifications only. Reopening a pending game should
        // still take the user to the verified dialog that blocks its launch.
        if !dispatched || (!waiting && self.prompt_seen) {
            return None;
        }
        let dialog = tasks.sole_dialog("steam")?;
        // A background notice opens the task's default window. Wait until
        // that action would reach this dialog before consuming the notice.
        if !waiting && tasks.owned_window("steam")?.window != dialog.window {
            return None;
        }
        (tasks.steam_prompt(dialog)
            && self
                .existing_windows
                .get(&tasks::WindowIdentity::from(dialog))
                != Some(&true))
        .then_some(dialog.window)
    }
}

impl GameLaunch {
    pub(super) fn for_steam(tasks: &Tasks) -> Self {
        Self {
            steam: Some(SteamLaunch::new(tasks)),
            ..Self::default()
        }
    }

    pub(super) fn is_steam(&self) -> bool {
        self.steam.is_some()
    }

    fn status(&self, steam_ready: bool) -> &'static str {
        if self.gate.candidate.is_some() {
            "正在确认游戏窗口"
        } else if self.started {
            "正在等待游戏窗口"
        } else if self.is_steam() {
            if steam_ready {
                "正在等待 Steam 启动游戏"
            } else {
                "正在启动 Steam"
            }
        } else {
            "正在准备启动"
        }
    }
}

impl Core {
    pub(super) fn game(&self, key: &str) -> Result<db::Record> {
        self.games
            .iter()
            .find(|r| r.id() == key)
            .cloned()
            .context("missing game")
    }
    pub(super) fn library_game(&self, record: &db::Record) -> Game {
        let id = record.id();
        let mut game = record.game(self.tasks.present(&id));
        game.task = self.save_badge(record);
        if game.state.running {
            game.state = self.home_run(&id);
        }
        if record.steam.is_some() {
            game.available = self.monitor.catalog.ready(record);
        } else if game.runner.platform().is_some() {
            game.readiness = self.runner_readiness(record);
        }
        game
    }

    pub(super) fn apply_maker_aliases(&self, game: &mut Game) {
        for maker in &mut game.makers {
            if let Some(aliases) = self.maker_aliases.get(&maker.id) {
                maker.aliases.clone_from(aliases);
            }
        }
    }

    pub(super) fn library(&mut self) {
        self.refresh_import_tiles();
        self.emit_library();
    }

    fn emit_library(&mut self) {
        self.patch_picker.invalidate_games();
        let mut games: Vec<_> = self
            .games
            .iter()
            .map(|r| {
                let mut game = self.library_game(r);
                self.apply_maker_aliases(&mut game);
                game
            })
            .collect();
        games.extend(self.monitor.home_imports.values().cloned());
        let menu_running = self.menu_running();
        self.monitor.home_runs.clear();
        self.monitor.home_runs.extend(
            games
                .iter()
                .filter(|game| game.state.running)
                .map(|game| (game.id.clone(), game.state)),
        );
        self.sync_game_menu_run(menu_running);
        let (apps, blurred_apps) = self.home_applications();
        self.ui.emit(
            Role::Home,
            Event::Library {
                games,
                icons: self.icons.clone(),
                apps,
                blurred_apps,
            },
        );
    }

    fn home_applications(&self) -> (Vec<Application>, Vec<String>) {
        let apps =
            self.app_preferences
                .project(&self.apps, self.steam_icon.as_deref(), &self.tasks);
        let mut blurred_apps: Vec<_> = self.blurred_apps.iter().cloned().collect();
        blurred_apps.sort_unstable();
        (apps, blurred_apps)
    }

    pub(super) fn emit_applications(&self) {
        let (apps, blurred_apps) = self.home_applications();
        self.ui.emit(
            Role::Home,
            Event::Applications {
                icons: self.icons.clone(),
                apps,
                blurred_apps,
            },
        );
    }

    fn refresh_non_game_run(&mut self, id: &str) {
        if id.starts_with("app:") {
            self.emit_applications();
        } else {
            self.library();
        }
    }

    fn home_run(&self, id: &str) -> GameState {
        let starting = self.monitor.game_launches.contains_key(id);
        GameState {
            running: true,
            starting,
            paused: self.pause.paused(id),
            stoppable: !starting
                && matches!(
                    self.background_exit(id),
                    Some(tasks::BackgroundExit::Game(_))
                ),
        }
    }

    /// Send only changed runs, never a full library for a process or pause
    /// update. A missing group means this install has finished.
    pub(super) fn sync_home_runs(&mut self) {
        let menu_running = self.menu_running();
        if menu_running.is_none() && !self.ui.alive(Role::Home) {
            return;
        }
        self.monitor.home_runs.retain(|id, _| {
            if self.tasks.present(id) {
                return true;
            }
            self.ui.emit(
                Role::Home,
                Event::GameState {
                    id: id.clone(),
                    state: GameState::default(),
                },
            );
            false
        });
        for id in self
            .tasks
            .groups
            .keys()
            .filter(|id| self.tasks.install(id).is_some())
        {
            let state = self.home_run(id);
            if self.monitor.home_runs.get(id) != Some(&state) {
                self.monitor.home_runs.insert(id.clone(), state);
                self.ui.emit(
                    Role::Home,
                    Event::GameState {
                        id: id.clone(),
                        state,
                    },
                );
            }
        }
        self.sync_game_menu_run(menu_running);
    }

    pub(super) fn set_preview_blur(&mut self, id: &str, blurred: bool) -> Result<()> {
        anyhow::ensure!(self.has_application(id), "找不到应用");
        let mut next = self.blurred_apps.clone();
        if blurred {
            next.insert(id.to_owned());
        } else {
            next.remove(id);
        }
        db::set(&self.db, "blurred_apps", &next)?;
        self.blurred_apps = next;
        self.emit_applications();
        self.cards();
        Ok(())
    }
    pub(super) fn protect_roots(&mut self) -> Result<()> {
        self.workflow.set_protected_roots(protected_roots(
            &self.paths,
            &self.games,
            &self.steam_roots,
        ))
    }
    pub(super) fn reload(&mut self) -> Result<()> {
        let games = db::list(&self.db)?;
        let refresh_disk = self.disk.active && games != self.games;
        let refresh_game = self.management_install(pages::GAME).is_some_and(|id| {
            self.games.iter().find(|game| game.install.id == id)
                != games.iter().find(|game| game.install.id == id)
        });
        self.maker_aliases = wdeck_workflow::makers::aliases(&self.db)?;
        self.game_sync_reload(&games);
        self.games = games;
        if self
            .monitor
            .launch_intent
            .as_ref()
            .is_some_and(|intent| !self.games.iter().any(|record| intent.applies(record)))
        {
            self.cancel_launch_intent();
        }
        if self.pages.view(Role::Home) == Some(View::Hidden) {
            self.render_page(Role::Home)?;
        }
        if refresh_game && self.pages.view(pages::GAME).is_some() {
            self.render_page(pages::GAME)?;
        }
        self.refresh_layout_installations()?;
        self.monitor.playtime.recheck();
        self.protect_roots()?;
        if refresh_disk {
            self.scan_disk(true)?;
        }
        self.refresh_update_catalog()?;
        self.library();
        self.cards();
        if self.pages.showing_game_input() {
            self.update_quick()?;
        }
        Ok(())
    }
    pub(super) fn save_game(&mut self, r: &db::Record) -> Result<()> {
        db::save(&self.db, r)?;
        self.reload()
    }
    pub(super) fn mark_played(&mut self, id: uuid::Uuid, at: i64) {
        if let Some(record) = self
            .games
            .iter_mut()
            .find(|record| record.install.id == id && record.last_played < at)
        {
            record.last_played = at;
            self.ui.emit(
                Role::Home,
                Event::GameVisited {
                    id: id.to_string(),
                    at,
                },
            );
        }
    }
    pub(super) fn card_list(&self) -> Vec<Card> {
        let mut list = Vec::new();
        if self.window_for(Role::Files).is_some() && self.known_task("files") {
            list.push(Card {
                id: "files".into(),
                title: "文件管理".into(),
                subtitle: "文件和存储".into(),
                close: Some(TaskClose::Internal {
                    label: "关闭".into(),
                }),
                ..Default::default()
            });
        }
        list.extend(self.management_cards());
        let pausing = self.downloads.count();
        if pausing > 0 {
            if let Some(card) = list
                .iter_mut()
                .find(|card| self.management.role(&card.id) == Some(pages::DOWNLOADS))
            {
                card.close_note = format!("{} · {} 项下载将暂停", card.title, pausing);
            }
        }
        if let Some(work) = self.updater.work_card() {
            if let Some(live) = list
                .iter_mut()
                .find(|card| self.management.role(&card.id) == Some(pages::UPDATES))
            {
                // The close action still targets only this live UI instance.
                live.subtitle = format!("Armada · {}", work.subtitle);
            } else {
                list.push(work);
            }
        }
        list.extend(self.workflow.cards().into_iter().filter_map(|mut card| {
            if self.import_hidden(&card.id) {
                return None;
            }
            card.close = self.import_close_action(&card.id);
            Some(card)
        }));
        for card in &mut list {
            card.preview = self.builtin_preview(&card.id);
        }
        let native = list.len();
        list.extend(self.tasks.cards(
            &self.games,
            &self.apps,
            &self.blurred_apps,
            &self.pending_launch,
            |w| self.ui.owns(w),
        ));
        for c in &mut list[native..] {
            if c.id == "steam" {
                c.art = self.steam_icon.clone().unwrap_or_default();
            }
            if (c.id == "steam" || c.id.starts_with("app:")) && !c.art.is_empty() {
                c.icon_revision = Some(self.icons.revision);
            }
        }
        let task = self.owner_task();
        for c in &mut list {
            if c.close == Some(TaskClose::Steam) && self.steam_install_pending() {
                c.close = None;
            }
            c.foreground = Some(&c.id) == task.as_ref();
            self.pause_card(c);
        }
        self.activity.mark_closing(&mut list);
        list.sort_by(|a, b| self.task_order(&a.id).cmp(&self.task_order(&b.id)));
        list
    }
    pub(super) fn task_order<'a>(&self, task: &'a str) -> (usize, &'a str) {
        (
            self.focus
                .history
                .iter()
                .position(|id| id == task)
                .unwrap_or(usize::MAX),
            task,
        )
    }
    pub(super) fn cards(&mut self) {
        self.sync_home_runs();
        if self.ui.alive(Role::Switcher) {
            let cards = self.card_list();
            self.reconcile_memory(&cards);
            self.ui.emit(Role::Switcher, Event::Tasks(cards));
        }
    }
    pub(super) fn stop_game_run(&mut self, task: &str, run: uuid::Uuid) -> Result<()> {
        if self.background_exit(task) != Some(tasks::BackgroundExit::Game(run)) {
            self.inform("游戏状态已变化，请重新选择");
            return Ok(());
        }
        if self.wake_before_close(task, None) {
            self.cards();
            return Ok(());
        }
        if self.queue_end_game(task, run, None).is_err() {
            self.inform("任务繁忙，请稍后重试");
        }
        Ok(())
    }

    pub(super) fn queue_end_game(
        &mut self,
        task: &str,
        run: uuid::Uuid,
        permit: Option<crate::switch_tasks::Permit>,
    ) -> Result<Instant> {
        let deadline = Instant::now() + Duration::from_secs(8);
        let steam = self
            .games
            .iter()
            .find(|r| r.id() == task)
            .and_then(|r| r.steam.clone());
        self.run
            .requests
            .try_send(Start::Terminate {
                deadline,
                task: task.into(),
                run,
                steam,
                permit,
            })
            .map_err(|_| anyhow::anyhow!("launch queue full"))?;
        self.activity.end_game(task, run, deadline);
        self.cards();
        Ok(deadline)
    }
    pub(super) fn send_close(&mut self, request: CloseRequest, foreground: bool) -> Result<()> {
        self.send_close_with(request, foreground, None, None)
            .map(|_| ())
    }

    pub(super) fn send_switch_window_close(
        &mut self,
        request: CloseRequest,
        permit: crate::switch_tasks::Permit,
        x11_valid_until: Option<Instant>,
    ) -> Result<crate::switch_tasks::Delivery> {
        self.send_close_with(request, false, Some(permit), x11_valid_until)?
            .context("window close was not sent")
    }

    fn send_close_with(
        &mut self,
        request: CloseRequest,
        foreground: bool,
        permit: Option<crate::switch_tasks::Permit>,
        x11_valid_until: Option<Instant>,
    ) -> Result<Option<crate::switch_tasks::Delivery>> {
        use crate::switch_tasks::Delivery;
        let mut delivery = None;
        match request {
            CloseRequest::Window {
                life,
                task,
                window,
                pid,
                start_time,
            } => {
                let Some(lifetime) = self
                    .tasks
                    .owned_window(&task)
                    .filter(|w| {
                        (permit.is_some() || life != 0)
                            && w.window == window
                            && self.tasks.life(w) == life
                            && w.pid == pid
                            && w.start_time == Some(start_time)
                            && w.supports_delete
                    })
                    .map(|w| w.lifetime)
                else {
                    self.inform("窗口已变化，请重新选择");
                    return Ok(None);
                };
                let request = if let Some(permit) = permit {
                    let deadline =
                        x11_valid_until.context("missing seat preflight for window close")?;
                    let request = platform::CheckedClose::new(move || {
                        permit.current() && Instant::now() < deadline
                    });
                    delivery = Some(Delivery::Window(request.clone()));
                    request
                } else {
                    if self.wake_before_close(&task, Some(window)) {
                        return Ok(None);
                    }
                    self.activity.requested_window_exit(
                        &task,
                        tasks::WindowIdentity {
                            window,
                            pid,
                            start_time: Some(start_time),
                        },
                        life,
                        foreground,
                    )
                };
                if let Err(error) = self.send_x(platform::Command::CheckedClose {
                    generation: self.focus.compositor,
                    window,
                    lifetime,
                    pid,
                    start_time,
                    request: request.clone(),
                }) {
                    self.activity.reject_window_exit(&request);
                    return Err(error);
                }
                if delivery.is_some() {
                    // An update's checked close still waits for the full task.
                    self.activity.requested_exit(&task);
                }
            }
            CloseRequest::Nested { task, run } => {
                if self.tasks.nested.get(&task) == Some(&run) {
                    let switch = permit.map(|permit| {
                        let (reply, receipt) = crossbeam_channel::bounded(1);
                        delivery = Some(Delivery::Nested(receipt));
                        (permit, reply)
                    });
                    self.run
                        .requests
                        .try_send(Start::CloseNested {
                            task: task.clone(),
                            run,
                            switch,
                        })
                        .map_err(|_| anyhow::anyhow!("launch queue full"))?;
                    self.activity.requested_exit(&task);
                }
            }
        }
        Ok(delivery)
    }
    pub(super) fn steam_install_pending(&self) -> bool {
        self.monitor.install_pending || self.steam_list.install_pending()
    }
    pub(super) fn shutdown_steam(&mut self) -> Result<()> {
        if self.patch_jobs.busy() {
            self.inform("请等待游戏补丁安装完成");
            return Ok(());
        }
        self.request_steam_exit(None, None)
    }
    pub(super) fn request_switch_steam_exit(
        &mut self,
        switch: crate::switch_tasks::SteamClose,
    ) -> Result<()> {
        self.request_steam_exit(None, Some(switch))
    }
    pub(super) fn request_steam_exit(
        &mut self,
        restart: Option<(Instant, Box<updater::SteamRestart>)>,
        switch: Option<crate::switch_tasks::SteamClose>,
    ) -> Result<()> {
        self.run
            .requests
            .try_send(Start::ShutdownSteam {
                restart,
                switch,
                busy: self.steam_install_pending()
                    || self.tasks.steam_busy(&self.games, &self.pending_launch),
            })
            .map_err(|_| anyhow::anyhow!("launch queue full"))?;
        self.activity.requested_exit("steam");
        self.inform("正在检查 Steam 能否退出");
        Ok(())
    }
    pub(super) fn retire_files(&mut self) -> Result<()> {
        // Revoke this provider's outstanding choices at logical close. The
        // delayed window teardown must not cancel any later request.
        self.close_file_provider()?;
        self.retire_files_preview();
        self.monitor.motion.forget_anchor("files");
        self.focus.forget("files");
        self.network.forget_ui(Role::Files);
        self.remove_after.insert(Role::Files);
        Ok(())
    }

    pub(super) fn close(&mut self, task: &str, action: TaskClose) -> Result<()> {
        if !self
            .card_list()
            .iter()
            .any(|c| c.id == task && c.close.as_ref() == Some(&action))
        {
            self.cards();
            return Ok(());
        }
        match action {
            TaskClose::EndGame { run } => self.stop_game_run(task, uuid::Uuid::try_parse(&run)?)?,
            TaskClose::Steam => self.shutdown_steam()?,
            TaskClose::Import { action, .. } => return self.close_import(task, action),
            TaskClose::Internal { .. } => return self.close_internal(task),
            TaskClose::Window {
                life,
                window,
                pid,
                start_time,
            } => {
                let close = if let Some(&run) = self.tasks.nested.get(task) {
                    CloseRequest::Nested {
                        task: task.into(),
                        run,
                    }
                } else {
                    CloseRequest::Window {
                        life,
                        task: task.into(),
                        window,
                        pid,
                        start_time,
                    }
                };
                // Only the explicit window fallback can produce a save dialog.
                if self.owner_task().as_deref() == Some(task) {
                    self.resume()?;
                    self.control.close_after_focus = Some((self.focus.epoch, close));
                } else {
                    self.send_close(close, false)?;
                }
            }
        }
        self.cards();
        Ok(())
    }

    // Internal clients can retire their own UI, never end an external game.
    pub(super) fn close_internal(&mut self, task: &str) -> Result<()> {
        if !self
            .card_list()
            .iter()
            .any(|c| c.id == task && matches!(c.close, Some(TaskClose::Internal { .. })))
        {
            return Ok(());
        }
        match task {
            "files" => {
                let active = self.owner_task().as_deref() == Some("files");
                self.retire_files()?;
                if active {
                    self.base_closed("files")?;
                } else {
                    self.retire_client(Role::Files);
                }
            }
            k if self.management.role(k).is_some() => {
                self.cancel_launch_task(k);
                self.close_management(k)?;
            }
            _ => return Ok(()),
        }
        self.cards();
        Ok(())
    }
    fn launch(&mut self, id: &str, action: Start, app: Option<u32>) -> Result<()> {
        self.launch_from(id, action, app, None)
    }

    fn launch_from(
        &mut self,
        id: &str,
        action: Start,
        app: Option<u32>,
        source: Option<scene::shortcuts::Origin>,
    ) -> Result<()> {
        if self.patch_jobs.busy()
            && (matches!(
                action,
                Start::Steam {
                    installed: false,
                    ..
                } | Start::Client
                    | Start::SteamLibrary(_)
            ) || self
                .games
                .iter()
                .any(|game| game.id() == id && self.patch_reserves(game)))
        {
            self.inform("请等待游戏补丁安装完成");
            return Ok(());
        }
        if !self.admit_task()
            || (self.updater.active() || self.updater.restart.is_some())
                && matches!(
                    &action,
                    Start::Steam { .. } | Start::Client | Start::SteamLibrary(_)
                )
        {
            self.inform("系统正忙，请稍后重试");
            return Ok(());
        }
        let install_request = matches!(
            action,
            Start::Steam {
                installed: false,
                ..
            }
        );
        let game_launch = match &action {
            Start::Game(..) => Some(GameLaunch::default()),
            Start::Steam {
                installed: true, ..
            } => Some(GameLaunch::for_steam(&self.tasks)),
            _ => None,
        };
        let already_open = self.known_task(id);
        if game_launch.is_some() && self.pending_launch.contains_key(id) {
            return Ok(());
        }
        // Resume the existing request even before the first process/window scan.
        if matches!(&action, Start::Desktop(..) | Start::Client)
            && self.pending_launch.contains_key(id)
            && !self.monitor.game_launches.contains_key(id)
        {
            if self.show_launch_card(id, None) {
                self.launching = Some(id.into());
                self.monitor.launch_gate = Default::default();
                self.find_launch()?;
            }
            return Ok(());
        }
        if self.tasks.present(id) && !install_request {
            if already_open {
                return self.open_task(id);
            }
            if id != "steam" {
                return self.push(Role::Home, View::Activity(id.into()));
            }
        }
        if self.pending_player.contains_key(id) {
            self.inform("正在检查存档，完成后即可再次启动");
            return Ok(());
        }
        if (self.steam_install_pending()
            || self
                .pending_launch
                .keys()
                .any(|id| id == "steam" || self.game(id).is_ok_and(|r| r.steam.is_some())))
            && matches!(
                &action,
                Start::Steam { .. } | Start::Client | Start::SteamLibrary(_)
            )
        {
            self.inform("请等待当前启动任务完成");
            return Ok(());
        }
        if self.run.requests.try_send(action).is_err() {
            self.inform("启动队列不可用，请稍后重试");
            return Ok(());
        }
        self.activity.begin(id);
        // Focusing an existing Steam window may finish the UI launch before
        // the runtime submits the URI. Only its acknowledgement releases this guard.
        self.monitor.install_pending |= install_request;
        self.tasks.bind(id, app);
        self.tasks.groups.entry(id.into()).or_default();
        if !already_open {
            self.pending_launch.insert(id.into(), Instant::now());
            self.monitor.launch_gate = LaunchGate {
                source,
                ..Default::default()
            };
            if source.is_some() {
                self.monitor.shortcut_starts.insert(id.into());
            }
            if let Some(game) = game_launch {
                self.monitor.game_launches.insert(id.into(), game);
                self.launching = None;
            } else {
                self.launching = Some(id.into());
            }
        }
        if self.notices.retire_task(id) {
            self.update_notices()?;
        }
        if install_request {
            self.refresh_steam_details()?;
        }
        if already_open {
            return self.open_task(id);
        }
        let shown = if self.monitor.game_launches.contains_key(id) {
            self.wait_for_game(id)?
        } else {
            self.refresh_non_game_run(id);
            source.is_none() && self.show_launch_card(id, None)
        };
        self.cards();
        if !shown {
            self.inform("正在启动…");
        }
        Ok(())
    }
    pub(super) fn can_install(&self, game: &db::Record) -> bool {
        game.steam.is_some()
            && !self.patch_jobs.busy()
            && !game.hidden
            && !self.tasks.present(&game.id())
            && !self.pending_launch.contains_key(&game.id())
            && !self.disk.blocks(game.install.id)
            && !self.transfers.blocks(game.install.id)
            && !self.workflow.reserves_install(&game.install)
            && !self.steam_install_pending()
            && (!wdeck_launcher::gamescope_x86() || self.monitor.catalog.steam_root.is_some())
            && self.monitor.catalog.state(game) == catalog::State::Absent
    }
    pub(super) fn install_steam(&mut self, game: &db::Record) -> Result<()> {
        let Some(app) = game.steam.clone().filter(|_| {
            self.accepts_page_reply(pages::GAME, self.focus.epoch)
                && self.management_install(pages::GAME) == Some(game.install.id)
                && self.games.iter().any(|record| record == game)
                && self.can_install(game)
        }) else {
            self.inform("安装状态已变化，请重新检查");
            return Ok(());
        };
        self.launch(
            "steam",
            Start::Steam {
                task: "steam".into(),
                deadline: Instant::now() + run::LAUNCH_TIMEOUT,
                app,
                installed: false,
                expected_root: if wdeck_launcher::gamescope_x86() {
                    self.monitor.catalog.steam_root.clone()
                } else {
                    None
                },
            },
            Some(769),
        )
    }
    pub(super) fn steam(&mut self) -> Result<()> {
        self.start_application(STEAM_APP_ID, None)
    }

    pub(super) fn open_full_steam_library(&mut self) -> Result<()> {
        if self.updater.frontend.writing() {
            self.inform("请等待 wDeck 更新完成");
            return Ok(());
        }
        if self.updater.active() || self.updater.restart.is_some() || self.steam_install_pending() {
            self.inform("请等待当前 Steam 操作完成");
            return Ok(());
        }
        let request = Start::SteamLibrary(Instant::now() + run::LAUNCH_TIMEOUT);
        if self.tasks.present("steam") || self.pending_launch.contains_key("steam") {
            if self.run.requests.try_send(request).is_err() {
                self.inform("Steam 操作队列已满，请重试");
                return Ok(());
            }
            self.open_task("steam")
        } else {
            self.launch("steam", request, Some(769))?;
            self.expect_steam_library();
            Ok(())
        }
    }
    pub(crate) fn open_firefox_install(&mut self, url: url::Url) -> Result<()> {
        let id = downloads::firefox::APP;
        let task = applications::task_id(id);
        let app = self
            .apps
            .iter()
            .find(|a| a.id == id)
            .context("Firefox unavailable")?
            .clone();
        let existing = self.tasks.desktop_runs.get(&task).map(|run| run.token);
        let request = Start::Desktop(
            app,
            Instant::now() + run::LAUNCH_TIMEOUT,
            Some(run::InstallPage { url, existing }),
        );
        if existing.is_some() {
            // Forward the address without binding another launch to this task.
            if !self.admit_task() || self.run.requests.try_send(request).is_err() {
                self.inform("系统正忙，请稍后重试");
                return Ok(());
            }
            if self.known_task(&task) {
                self.open_task(&task)?;
            }
            return Ok(());
        }
        if self.pending_launch.contains_key(&task) || self.tasks.present(&task) {
            self.inform("Firefox 正在启动，请稍后重试");
            return Ok(());
        }
        self.launch(&task, request, None)
    }
    pub(super) fn application(&mut self, id: &str) -> Result<()> {
        ensure!(id != STEAM_APP_ID, "absent application");
        self.start_application(id, None)
    }

    pub(crate) fn start_application(
        &mut self,
        id: &str,
        source: Option<scene::shortcuts::Origin>,
    ) -> Result<()> {
        if id == STEAM_APP_ID {
            return self.launch_from("steam", Start::Client, Some(769), source);
        }
        let app = self
            .apps
            .iter()
            .find(|x| x.id == id)
            .context("absent application")?
            .clone();
        self.launch_from(
            &applications::task_id(id),
            Start::Desktop(app, Instant::now() + run::LAUNCH_TIMEOUT, None),
            None,
            source,
        )
    }
    pub(super) fn game_action(&mut self, id: &str, action: GameAction) -> Result<()> {
        self.game_action_inner(id, action, None)
    }

    fn game_action_inner(
        &mut self,
        id: &str,
        action: GameAction,
        continuation: Option<LaunchIntent>,
    ) -> Result<()> {
        if action == GameAction::ImportTask {
            return self.open_import_tile(id);
        }
        let Ok(mut r) = self.game(id) else {
            self.inform("游戏已不可用，请重新选择");
            return Ok(());
        };
        if self.disk.blocks(r.install.id) {
            self.inform("请先完成存储管理操作");
            return Ok(());
        }
        let home = Role::Home;
        let browse = matches!(
            action,
            GameAction::Menu | GameAction::Details | GameAction::Settings
        );
        if !browse
            && self.patch_reserves(&r)
            && !matches!(action, GameAction::Patch | GameAction::Favorite)
        {
            self.inform("请等待游戏补丁安装完成");
            return Ok(());
        }
        if self.transfers.blocks(r.install.id) && continuation.is_some() {
            self.inform("请先完成此游戏的跨盘迁移");
            return Ok(());
        }
        if self.transfers.blocks(r.install.id) && !browse {
            return self.begin_transfer(r.install.id);
        }
        if r.hidden && !matches!(action, GameAction::Restore) {
            self.inform("请先从已隐藏的游戏中恢复");
            return Ok(());
        }
        if self.repairing(r.install.id) && !browse {
            self.inform("请先完成此游戏的修复");
            return Ok(());
        }
        let resuming_move =
            action == GameAction::Relocate && self.workflow.relocating(&r.install.id);
        if !resuming_move
            && !browse
            && action != GameAction::Favorite
            && self.workflow.reserves_install(&r.install)
        {
            self.inform("请先在导入器中处理此游戏的文件操作");
            return Ok(());
        }
        if matches!(
            action,
            GameAction::Relocate | GameAction::Remove | GameAction::Metadata
        ) && self.preparing_game(r.install.id)
        {
            self.inform("请先完成或取消游戏准备");
            return Ok(());
        }
        match action {
            GameAction::ImportTask => return Ok(()),
            GameAction::Menu => return self.push(home, View::GameMenu(id.into())),
            GameAction::Stop => return self.confirm_background_exit(home, id),
            GameAction::Runner(_) | GameAction::Prepare => {
                let expected = if action == GameAction::Prepare {
                    GameAction::Runner(RunnerReadiness::Prepare)
                } else {
                    action
                };
                if self.library_game(&r).primary_action() != expected {
                    self.inform("运行状态已变化，请重新选择操作");
                    self.library();
                    return Ok(());
                }
                return self.open_runner(&r, action != GameAction::Prepare);
            }
            GameAction::Relocate => {
                if !self.steam_mutations_allowed() {
                    self.inform(catalog::STEAM_PROTECTION_INCOMPLETE);
                } else if r.steam.is_some()
                    || (!self.workflow.outside_library(&r.install)
                        && !self.workflow.relocating(&r.install.id))
                {
                    self.inform("仅支持库外的本地游戏");
                } else if self.tasks.present(id)
                    || self.pending_launch.contains_key(id)
                    || self.pending_player.contains_key(id)
                    || self.archives.busy_for_repair(r.install.id)
                {
                    self.inform("请先退出游戏并结束存档操作");
                } else if !self.workflow.relocating(&r.install.id)
                    && self.archives.removal_guard(r.install.id).is_err()
                {
                    self.inform("无法确认存档可安全移动，请先在存档页处理未完成的操作");
                } else if !self.workflow.relocating(&r.install.id) {
                    self.route_default_move(r)?;
                } else {
                    match self.workflow.relocate(&self.db, r.install) {
                        Ok(out) => self.import_result(out, true)?,
                        Err(_) => self.inform("无法安全移动，请核对原目录、目标库和正在进行的任务"),
                    }
                }
            }
            GameAction::Play => {
                let Some(source) = self.focus.active().filter(|target| {
                    target
                        .role
                        .is_some_and(|role| self.accepts_page_reply(role, self.focus.epoch))
                }) else {
                    return Ok(());
                };
                if self
                    .monitor
                    .launch_intent
                    .as_ref()
                    .is_some_and(|launch| launch.repeated(&r, &source))
                    && !self.tasks.present(id)
                {
                    return Ok(());
                }
                self.cancel_launch_intent();
                if self.ending_task(id) {
                    return self.push(home, View::Activity(id.into()));
                }
                if self.monitor.game_launches.contains_key(id)
                    && !self.game_launch_active(id, Instant::now())
                {
                    self.expire_launches()?;
                }
                if let Some(launch) = self.monitor.game_launches.get(id) {
                    let target = self.tasks.launch_target(id);
                    if let Some(target) =
                        target.filter(|target| launch.gate.ready(Some(target), Instant::now()))
                    {
                        return self.open_ready_window(target);
                    }
                    self.wait_for_game(id)?;
                    return Ok(());
                }
                if self.known_task(id) {
                    return self.open_task(id);
                }
                if self.tasks.present(id) || self.pending_player.contains_key(id) {
                    return self.push(home, View::Activity(id.into()));
                }
                if self.pending_launch.contains_key(id) || self.dispatched.contains(id) {
                    return Ok(());
                }
                if self.preparing_game(r.install.id) || self.archives.busy_for_repair(r.install.id)
                {
                    self.inform("请先完成游戏准备或存档操作");
                    return Ok(());
                }
                if r.install.runner.platform().is_some()
                    && self.library_game(&r).primary_action() != GameAction::Play
                {
                    self.inform("运行状态已变化，请重新选择操作");
                    self.library();
                    return Ok(());
                }
                let first = r.last_played == 0 && self.layouts.needs_choice(&self.db, id)?;
                let at_home = source.role == Some(home);
                let launch = continuation.unwrap_or_else(|| LaunchIntent::new(&r, source));
                if first && matches!(launch.step, Some(Step::Layout | Step::Home)) {
                    self.inform("启动布局已变化，请重新选择");
                    return Ok(());
                }
                if let Some(app) = r.steam.clone() {
                    if !self.monitor.catalog.ready(&r) {
                        self.open_game_view(
                            r.install.id,
                            View::Game(id.into(), crate::pages::GameTab::Install),
                        )?;
                    } else if first {
                        return self.plan_launch(launch, Step::Layout);
                    } else if !at_home {
                        return self.plan_launch(launch, Step::Home);
                    } else {
                        self.launch(
                            id,
                            Start::Steam {
                                task: id.into(),
                                deadline: Instant::now() + run::LAUNCH_TIMEOUT,
                                app: app.clone(),
                                installed: true,
                                expected_root: if wdeck_launcher::gamescope_x86() {
                                    self.monitor.catalog.steam_root.clone()
                                } else {
                                    None
                                },
                            },
                            app.parse().ok(),
                        )?;
                    }
                } else {
                    if wdeck_launcher::gamescope_x86()
                        && r.install.runner == Runner::Proton
                        && r.options.runtime.as_ref().is_none_or(|fingerprint| {
                            self.control.runtime.installs.exact(fingerprint).is_none()
                        })
                    {
                        if launch.step.is_some() {
                            self.inform("运行器已变化，请重新确认启动");
                            return Ok(());
                        }
                        return self.plan_launch(launch, Step::Runtime);
                    }
                    if !first && !at_home {
                        return self.plan_launch(launch, Step::Home);
                    }
                    match pin_for_launch(&mut r, self.control.runtime.recommended()) {
                        Some(true) if !first => self.save_game(&r)?,
                        Some(_) => {}
                        None => {
                            self.monitor
                                .catalog
                                .start(|| self.workers.queue(Work::ManualScan));
                            self.inform("尚未检测到 Proton，请在「系统 → 更新」中检查后重试");
                            return Ok(());
                        }
                    }
                    if first {
                        return self.plan_launch(launch, Step::Layout);
                    }
                    if launch.step != Some(Step::Sync) && self.sync_enabled(r.install.id) {
                        return self.plan_launch(launch, Step::Sync);
                    }
                    let ticket = self.runner_ticket(&r)?;
                    self.launch(
                        id,
                        Start::Game(Box::new(r), Instant::now() + run::LAUNCH_TIMEOUT, ticket),
                        None,
                    )?;
                }
            }
            GameAction::Details => self.open_game_view(
                r.install.id,
                View::Game(id.into(), crate::pages::GameTab::Install),
            )?,
            GameAction::Profile => self.open_layout(Some(id.into()))?,
            GameAction::Saves => self.open_saves(&r)?,
            GameAction::Favorite => {
                r.favorite = !r.favorite;
                self.save_game(&r)?;
            }
            GameAction::Metadata => {
                let out = self.workflow.edit_with_steam_app(
                    r.install,
                    r.steam.as_deref().and_then(|id| id.parse().ok()),
                )?;
                self.import_result(out, true)?;
            }
            GameAction::Settings => self.open_game_management(&r)?,
            GameAction::Patch => self.open_game_patch(r.install.id)?,
            GameAction::Remove
                if self.tasks.present(id) || self.pending_launch.contains_key(id) =>
            {
                self.inform("请先退出游戏")
            }
            GameAction::Remove if self.workflow.editing(&r.install.id) => {
                self.inform("请先结束资料编辑")
            }
            GameAction::Remove if self.focus.valid(self.focus.epoch, home) => {
                self.push(home, View::Remove(id.into()))?
            }
            GameAction::Remove => self.open_game_view(r.install.id, View::Remove(id.into()))?,
            GameAction::Restore => {
                if r.hidden {
                    db::set_hidden(&self.db, id, false)?;
                    self.reload()?;
                }
            }
        }
        Ok(())
    }
    pub(crate) fn wait_for_shortcut(
        &mut self,
        task: String,
        source: scene::shortcuts::Origin,
    ) -> Result<()> {
        self.monitor.shortcut_starts.insert(task.clone());
        self.launching = Some(task);
        self.monitor.launch_gate = LaunchGate {
            source: Some(source),
            ..Default::default()
        };
        self.find_launch()
    }

    pub(crate) fn cancel_shortcut_launch(&mut self) {
        if self.monitor.launch_gate.source.is_some() {
            self.launching = None;
            self.monitor.launch_gate = Default::default();
        }
    }

    pub(super) fn launch_focused(&mut self, task: &str) -> bool {
        self.monitor.shortcut_starts.remove(task);
        self.clear_launch_card(task);
        self.pending_launch.remove(task);
        self.dispatched.remove(task);
        if self.launching.as_deref() == Some(task) {
            self.launching = None;
            self.monitor.launch_gate = Default::default();
        }
        self.monitor.game_launches.remove(task).is_some()
    }

    pub(super) fn application_launch_active(&self, id: &str) -> bool {
        self.launching.as_deref() == Some(id)
            && self
                .pending_launch
                .get(id)
                .is_some_and(|start| start.elapsed() < run::LAUNCH_TIMEOUT)
    }

    pub(super) fn game_launch_active(&self, id: &str, now: Instant) -> bool {
        self.monitor.game_launches.contains_key(id)
            && self
                .pending_launch
                .get(id)
                .is_some_and(|start| now.saturating_duration_since(*start) < run::LAUNCH_TIMEOUT)
    }

    pub(super) fn wait_for_game(&mut self, id: &str) -> Result<bool> {
        let Some(launch) = self.monitor.game_launches.get(id) else {
            return Ok(false);
        };
        let status = launch.status(self.tasks.steam_ready);
        if !self.show_launch_card(id, Some(status)) {
            return Ok(false);
        }
        self.find_launch()?;
        Ok(true)
    }

    pub(super) fn launch_focus_failed(&mut self, target: &focus::Target) {
        if let Some(launch) = self.monitor.game_launches.get_mut(&target.task) {
            launch.gate.failed(target);
        } else if self.launching.as_ref() == Some(&target.task) {
            self.monitor.launch_gate.failed(target);
        }
    }

    pub(super) fn launch_steam_prompt(&mut self, xid: u32) -> Option<focus::Target> {
        let id = self.waiting_game()?.to_owned();
        let window = self.tasks.windows.iter().find(|w| w.window == xid)?;
        if !self.tasks.steam_prompt(window)
            || self.focus.phase != focus::Phase::Idle
            || !self.focus.confirmed
            || !self.focus.current.as_ref()?.base_exposed()
            || self.monitor.motion.closing(self.focus.epoch)
            || !self.launch_handoff_allowed()
            || !self.monitor.seat.accepts_input()
            || self.switching.blocks_commands()
            || self.ending_task(&id)
            || self.ending_task("steam")
            || !self.game_launch_active(&id, Instant::now())
            || self.tasks.launch_target(&id).is_some()
        {
            return None;
        }
        let steam = self
            .monitor
            .game_launches
            .get_mut(&id)
            .and_then(|launch| launch.steam.as_mut())?;
        // Only actual keyboard focus can take the legacy path for a new
        // ordinary client window. A decision dialog must be unambiguous.
        if window.dialog() && self.tasks.sole_dialog("steam")?.window != xid {
            return None;
        }
        if !self.dispatched.contains(&id)
            && (window.dialog()
                || steam
                    .existing_windows
                    .contains_key(&tasks::WindowIdentity::from(window)))
        {
            return None;
        }
        steam.prompt_seen = true;
        self.monitor.playtime.steam_launch_prompt();
        Some(focus::Target {
            task: "steam".into(),
            role: None,
            window: xid,
            app_id: window.app_id,
        })
    }

    pub(super) fn launch_handoff_allowed(&self) -> bool {
        !self.control.idle.input_blocked() && self.control.leaving.is_none()
    }

    fn find_game_launches(&mut self, now: Instant) -> Result<bool> {
        let can_handoff = self.launch_handoff_allowed();
        let foreground = self.waiting_game().map(str::to_owned);
        let ids: Vec<_> = self.monitor.game_launches.keys().cloned().collect();
        for id in ids {
            if self.activity.ending(&id)
                || self.pause.awaiting_close(&id)
                || !self.game_launch_active(&id, now)
            {
                continue;
            }
            let target = self.tasks.launch_target(&id);
            let game_visible = target.is_some();
            let launch = self.monitor.game_launches.get_mut(&id).expect("launch");
            let decision = launch.gate.observe(target.clone(), now);
            let status = launch.status(self.tasks.steam_ready);
            let waiting = foreground.as_ref() == Some(&id) && can_handoff;
            if let Some(target) = target.filter(|_| decision != LaunchDecision::Wait) {
                if waiting && decision == LaunchDecision::Focus {
                    self.open_ready_window(target)?;
                    return Ok(true);
                }
                self.launch_focused(&id);
                self.cards();
                if self.owner_task().as_ref() != Some(&id) {
                    let (name, _) = self.task_identity(&id);
                    self.banner(Toast {
                        id,
                        title: if decision == LaunchDecision::Notify {
                            "无法自动切换到游戏"
                        } else {
                            "游戏已就绪"
                        }
                        .into(),
                        body: name,
                        ..Default::default()
                    });
                }
            } else if let Some(prompt) = launch.steam.as_ref().and_then(|steam| {
                steam.pending_dialog(
                    &self.tasks,
                    waiting,
                    !game_visible && self.dispatched.contains(&id),
                )
            }) {
                if waiting {
                    if let Some(base) = self.launch_steam_prompt(prompt) {
                        self.request_focus(focus::Scene { base, layer: None })?;
                        return Ok(true);
                    }
                    self.show_launch_card(&id, Some(status));
                    continue;
                }
                launch.steam.as_mut().expect("Steam prompt").prompt_seen = true;
                if self.owner_task().as_deref() != Some("steam") {
                    let (name, _) = self.task_identity(&id);
                    self.banner(Toast {
                        id: "steam".into(),
                        title: "Steam 需要操作".into(),
                        body: name,
                        ..Default::default()
                    });
                }
            } else if waiting {
                self.show_launch_card(&id, Some(status));
            }
        }
        Ok(foreground.is_some())
    }

    pub(super) fn find_launch(&mut self) -> Result<()> {
        let now = Instant::now();
        self.monitor.launch_timer = None;
        self.recheck_window_owner()?;
        if self.focus.target.is_some()
            || self.waiting.is_some()
            || !self.focus.confirmed
            || self.monitor.motion.closing(self.focus.epoch)
        {
            return Ok(());
        }
        if !self.find_game_launches(now)? {
            self.find_application_launch(now)?;
        }
        let deadline = self
            .monitor
            .game_launches
            .values()
            .filter_map(|launch| launch.gate.next_check(now))
            .chain(self.monitor.launch_gate.next_check(now))
            .min();
        self.monitor.launch_timer = deadline.map(crossbeam_channel::at);
        Ok(())
    }

    fn find_application_launch(&mut self, now: Instant) -> Result<()> {
        let superseded = self
            .pending_launch
            .keys()
            .chain(
                self.monitor
                    .shortcut_starts
                    .iter()
                    .filter(|id| !self.pending_launch.contains_key(*id)),
            )
            .filter(|k| {
                self.launching.as_ref() != Some(*k)
                    && !self.monitor.game_launches.contains_key(*k)
                    && self.known_task(k)
            })
            .cloned()
            .collect::<Vec<_>>();
        for id in superseded {
            self.launch_focused(&id);
            if self.owner_task().as_deref() != Some(&id) {
                let (name, _) = self.task_identity(&id);
                self.banner(Toast {
                    id,
                    title: "应用已就绪".into(),
                    body: name,
                    ..Default::default()
                });
            }
        }
        let Some(id) = self.launching.clone() else {
            return Ok(());
        };
        let target = self.tasks.launch_target(&id);
        let decision = self.monitor.launch_gate.observe(target.clone(), now);
        if decision == LaunchDecision::Wait {
            return Ok(());
        }
        if let Some(target) = target.filter(|_| {
            decision == LaunchDecision::Focus
                && match self.monitor.launch_gate.source {
                    Some(source) => self.shortcut_live(source, &id),
                    None => {
                        self.waiting_launch() == Some(id.as_str())
                            || (id == "steam" && self.waiting_steam_library())
                    }
                }
                && self.application_launch_active(&id)
                && self.launch_handoff_allowed()
        }) {
            return self.open_ready_window(target);
        }
        self.launch_focused(&id);
        if self.owner_task().as_ref() != Some(&id) {
            let (name, _) = self.task_identity(&id);
            self.banner(Toast {
                id,
                title: if decision == LaunchDecision::Notify {
                    "无法自动切换到应用"
                } else {
                    "应用已就绪"
                }
                .into(),
                body: name,
                ..Default::default()
            });
        }
        Ok(())
    }
    pub(super) fn expire_launches(&mut self) -> Result<()> {
        let expired = self
            .pending_launch
            .iter()
            .filter(|(_, t)| t.elapsed() >= run::LAUNCH_TIMEOUT)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in expired {
            if self.ending_task(&id) {
                continue;
            }
            let game = self.monitor.game_launches.remove(&id).is_some();
            if game {
                self.clear_launch_card(&id);
                self.inform("启动等待超时，仍在核对进程");
            } else if self.launching.as_ref() == Some(&id) {
                self.clear_launch_card(&id);
                self.launching = None;
                self.monitor.launch_gate = Default::default();
                self.inform("启动等待超时，仍在核对进程");
            }
            // A slow filesystem operation may still hold the install or its saves.
            // Keep ownership until an error/exit or an acknowledged Steam URI.
            if id == "steam" && self.run.steam_starting && self.dispatched.contains(&id) {
                // The updater can still be downloading. Retire the deadline
                // without marking its first window as seen.
                self.pending_launch.remove(&id);
                self.dispatched.remove(&id);
                continue;
            }
            if self.dispatched.remove(&id)
                && self.tasks.groups.get(&id).is_some_and(|g| g.is_empty())
                && !self.tasks.steam_games.contains(&id)
            {
                self.forget_run(&id)?;
                self.record_failure(
                    &id,
                    activity::Failure::Launch("启动超时，未发现正在运行的应用"),
                )?;
            } else if self.tasks.groups.get(&id).is_some_and(|g| !g.is_empty()) {
                self.pending_launch.remove(&id);
                if !game {
                    self.inform("应用仍在运行，尚未发现窗口");
                }
            }
            if game && self.tasks.present(&id) {
                self.cards();
            }
        }
        if !self.pending_launch.is_empty() {
            self.find_launch()?;
        }
        Ok(())
    }
    fn refresh_task_notice(&mut self, id: &str) -> Result<()> {
        if self.pages.view(Role::Shell) == Some(View::Shelf(ShelfTab::Notices))
            && self.notices.expanded_task() == Some(id)
        {
            self.update_notices()?;
        }
        Ok(())
    }
    fn forget_run(&mut self, id: &str) -> Result<()> {
        self.monitor.playtime.closed(&self.db, id, Instant::now());
        self.launch_focused(id);
        self.monitor.motion.forget_anchor(id);
        self.focus.forget(id);
        self.management.forget_source(id);
        self.ui.resources.forget(id);
        self.pause.forget(id);
        self.layouts.set_xbox_run(id, None);
        self.tasks.remove(id);
        self.activity.clear_exit(id);
        self.refresh_task_notice(id)?;
        if self.tasks.install(id).is_some() {
            self.retire_temporary_layout(id)?;
        }
        self.base_closed(id)?;
        if self.tasks.install(id).is_none() {
            self.refresh_non_game_run(id);
        }
        self.cards();
        Ok(())
    }
    fn register_desktop_run(&mut self, task: String, run: crate::switch_tasks::DesktopRun) -> bool {
        self.tasks.bind(&task, None);
        let started = self
            .tasks
            .groups
            .insert(task.clone(), run.members.clone())
            .is_none();
        self.tasks.desktop_runs.insert(task, run);
        started
    }

    pub(super) fn runtime(&mut self, event: Update) -> Result<()> {
        self.monitor.playtime.recheck();
        let steam_refresh = match &event {
            Update::Steam { .. }
            | Update::SteamStarting
            | Update::SteamWatch(_)
            | Update::SteamCloseFailed(_)
            | Update::InstallSubmitted(_)
            | Update::SteamListSubmitted(..) => true,
            Update::Error(task, _) | Update::Dispatched(task) | Update::Finished(task) => {
                task == "steam" || self.tasks.steam_games.contains(task)
            }
            _ => false,
        };
        match event {
            Update::LocalCensusLost(lost) => {
                self.tasks.local_census_lost = lost;
                self.cards();
                self.refresh_steam_menu()?;
                return self.refresh_activity();
            }
            Update::SteamProofLost { isolation_lost } => {
                self.tasks.expire_steam_census();
                self.updater.steam_lease(None, &self.paths.home);
                self.refresh_steam_update_view()?;
                if isolation_lost {
                    self.steam_bindings(vec![]);
                    self.pause.verify_windows(&self.tasks);
                }
                self.cards();
                self.refresh_steam_menu()?;
                return self.refresh_activity();
            }
            Update::Controller(task, binding) => {
                if self.tasks.present(&task) {
                    self.layouts.set_xbox_run(&task, Some(binding.run));
                    self.tasks.pads.insert(task, binding);
                }
                return Ok(());
            }
            Update::Freezer(task, run, freezer) => {
                self.pause.register(task, run, freezer);
                return Ok(());
            }
            Update::Resources(task, group) => {
                self.ui.resources.bind(&task, group);
                return Ok(());
            }
            Update::Nested(task, run) => {
                if self.tasks.present(&task) {
                    self.tasks.nested.insert(task, run);
                }
            }
            Update::StopOffer(task, offer) => {
                if self.tasks.present(&task) {
                    if let Some(offer) = offer {
                        self.tasks.stoppable.insert(task, offer);
                    } else {
                        self.tasks.stoppable.remove(&task);
                    }
                    self.cards();
                }
            }
            Update::EndResult {
                task,
                run,
                deadline,
                result,
            } => {
                self.power_delivery(&task, run, deadline, &result);
                self.switch_close
                    .end_delivery(&task, run, deadline, &result);
                if !self.activity.ending_run(&task, run, deadline) {
                    return Ok(());
                }
                // Only retire the launch UI after a verified delivery. The game
                // keeps its install lock until the process census and save checks finish.
                if result.is_ok() {
                    self.launch_focused(&task);
                }
                if !matches!(result, Ok(wdeck_launcher::EndDelivery::Complete)) {
                    self.activity.clear_exit(&task);
                    self.inform(if result.is_ok() {
                        "部分游戏进程未能结束，请重试"
                    } else {
                        "无法确认游戏进程，请重新选择任务"
                    });
                }
                self.cards();
            }
            Update::Warning(message) => self.inform(message),
            Update::SteamWatch(watch) => self.updater.watch_steam(watch),
            Update::SteamStarting => {
                self.tasks.expire_steam_census();
                self.updater.steam_lease(None, &self.paths.home);
                self.steam_list_client(None)?;
                self.run.steam_starting = true;
                self.tasks.steam_ready = false;
                self.tasks.steam_lease = None;
                self.tasks.bind("steam", Some(769));
                self.tasks.groups.entry("steam".into()).or_default().clear();
                if wdeck_launcher::gamescope_x86() {
                    self.workers.queue(Work::Scan);
                }
                self.cards();
            }
            Update::SteamRestartReady(ticket) => {
                let restart = self.updater.restart.take().filter(|(t, _)| *t == ticket);
                self.runtime(Update::Finished("steam".into()))?;
                if restart.is_some()
                    && ticket > Instant::now()
                    && !self.updater.active()
                    && !self.updater.frontend.writing()
                    && !self.tasks.present("steam")
                    && self.control.leaving.is_none()
                {
                    self.steam()?;
                    self.updater.expect_steam_restart(restart);
                }
            }
            Update::SteamCloseFailed(message) => {
                self.updater.steam_close_failed(&self.paths.home);
                self.activity.clear_exit("steam");
                self.cards();
                self.inform(message);
            }
            Update::SteamListSubmitted(receipt, error) => {
                self.steam_list_submitted(receipt, error)?
            }
            Update::InstallSubmitted(error) => {
                self.monitor.install_pending = false;
                match error {
                    Some(reason) => self.runtime(Update::Error("steam".into(), reason))?,
                    None => self.runtime(Update::Dispatched("steam".into()))?,
                }
            }
            Update::Dispatched(task) => {
                if self.pending_launch.contains_key(&task) {
                    if let Some(launch) = self.monitor.game_launches.get_mut(&task) {
                        launch.started = true;
                    }
                    self.dispatched.insert(task);
                    self.find_launch()?;
                }
            }
            Update::GameStarted(task) => {
                if let Some(launch) = self.monitor.game_launches.get_mut(&task) {
                    launch.started = true;
                    self.find_launch()?;
                }
            }
            Update::Processes { task, run, members } => {
                if !self.pause.accepts_processes(&task, run) {
                    return Ok(());
                }
                if let Some(run) = run {
                    self.tasks.local_runs.insert(task.clone(), run);
                }
                self.tasks.groups.insert(task.clone(), members);
                self.prune_windows();
                self.pause.members_changed(&task, &self.tasks);
                self.find_launch()?;
                self.cards();
            }
            Update::LocalExited { task, run } => {
                if self
                    .tasks
                    .local_runs
                    .get(&task)
                    .is_some_and(|current| *current != run)
                {
                    return Ok(());
                }
                self.pending_player.insert(task.clone(), run);
                self.switch_close.local_exited(&task, run);
                self.power_local_exited(&task, run);
            }
            Update::DesktopRun { task, run } => {
                if let Some(run) = run {
                    if self.register_desktop_run(task, run) {
                        self.emit_applications();
                    }
                } else {
                    self.tasks.desktop_runs.remove(&task);
                    if let Some(group) = self.tasks.groups.get_mut(&task) {
                        group.clear();
                    }
                }
                self.prune_windows();
                self.find_launch()?;
                self.cards();
            }
            Update::DesktopsRestored(apps) => {
                let mut started = false;
                for run in apps {
                    started |= self.register_desktop_run(format!("app:{}", run.desktop_id), run);
                }
                if started {
                    self.emit_applications();
                }
                self.prune_windows();
                self.mark_switch_desktops_restored()?;
                self.cards();
            }
            Update::Finished(id) => {
                let missed = self.pending_launch.contains_key(&id)
                    && id != "steam"
                    && !self.ending_task(&id)
                    && !self.known_task(&id);
                if id == "steam" {
                    self.run.steam_starting = false;
                    self.updater.restart = None;
                    self.updater.stop_watching();
                    self.activity.clear_exit("steam");
                    self.tasks.steam_ready = false;
                    self.tasks.expire_steam_census();
                    self.steam_list_client(None)?;
                    // The runtime's event queue is ordered. An unacknowledged
                    // launch can already belong to the next Steam instance.
                    let mut old = std::mem::take(&mut self.tasks.steam_games);
                    old.extend(
                        self.dispatched
                            .iter()
                            .filter(|k| k.as_str() != "steam")
                            .cloned(),
                    );
                    for key in old {
                        self.forget_run(&key)?;
                    }
                    self.workers.queue(Work::Scan);
                    if self.pending_launch.contains_key(&id) && !self.dispatched.contains(&id) {
                        self.tasks.groups.entry(id).or_default().clear();
                        self.prune_windows();
                        self.cards();
                        return Ok(());
                    }
                }
                self.forget_run(&id)?;
                if id == "steam" {
                    self.updater
                        .client_probe(&self.paths.home, updater::Request::Local);
                }
                if missed {
                    self.record_failure(
                        &id,
                        activity::Failure::Launch("程序已退出，没有找到可切换的窗口"),
                    )?;
                }
            }
            Update::Steam {
                ready,
                lease,
                clients,
                games,
                unassigned_steam,
                isolated,
            } => {
                let present = self.tasks.present("steam");
                self.run.steam_starting = false;
                let mut fresh = HashSet::new();
                self.tasks.steam_ready = ready;
                self.tasks.steam_census_current = ready;
                self.tasks.unassigned_steam = unassigned_steam;
                self.steam_list_client(ready.then_some(lease.client))?;
                self.tasks.steam_lease = ready.then_some(lease);
                self.updater
                    .steam_lease(self.tasks.steam_lease.as_ref(), &self.paths.home);
                self.tasks.bind("steam", Some(769));
                self.tasks.groups.insert("steam".into(), clients);
                for (appid, group) in games {
                    let Some(id) = db::steam_id(&appid).map(|i| i.to_string()) else {
                        continue;
                    };
                    fresh.insert(id.clone());
                    self.tasks.bind(&id, appid.parse().ok());
                    self.tasks.groups.insert(id, group);
                }
                for key in self
                    .tasks
                    .steam_games
                    .difference(&fresh)
                    .cloned()
                    .collect::<Vec<_>>()
                {
                    self.forget_run(&key)?;
                }
                self.tasks.steam_games = fresh;
                self.prune_windows();
                self.steam_bindings(isolated);
                self.pause.verify_windows(&self.tasks);
                self.find_launch()?;
                self.cards();
                if !present {
                    self.library();
                }
            }
            Update::ProjectionUnavailable { task, run } => {
                if self.pending_player.get(&task) == Some(&run) {
                    self.player_complete(
                        &task,
                        Err(run::reason(wdeck_launcher::LauncherError::SaveIsolation)),
                    )?;
                }
            }
            Update::PlayerSettled { task, run, result } => {
                if self.pending_player.get(&task) != Some(&run) {
                    return Ok(());
                }
                self.power_player_settled(&task, run, result.is_err());
                self.switch_close
                    .player_settled(&task, run, result.is_err());
                self.pending_player.remove(&task);
                if let Ok(install) = uuid::Uuid::parse_str(&task) {
                    if result.is_ok() {
                        self.sync_exit(install)?;
                    }
                    let changed = self.archives.after_play(install);
                    self.save_result(changed)?;
                    self.refresh_save_summary(install)?;
                }
                self.player_complete(&task, result)?;
            }
            Update::RuntimeRejected(task, error) => {
                let pending = self.pending_launch.contains_key(&task);
                let waiting = self.waiting_game() == Some(task.as_str());
                let matches_page = match self.pages.view(Role::Home) {
                    None => true,
                    Some(View::Game(id, _) | View::GameMenu(id) | View::Activity(id)) => id == task,
                    _ => false,
                };
                self.runtime(Update::Error(task.clone(), run::reason(error)))?;
                self.workers.queue(Work::Scan);
                if pending && waiting && matches_page {
                    let game = self.game(&task);
                    if let Ok(game) = game {
                        // A rejection is a settled request. A later review may
                        // change the pin, never resume that request.
                        self.start_review(Role::Home, &game)?;
                    }
                }
                return Ok(());
            }
            Update::Error(task, message) => {
                if task == "steam" && (self.run.steam_starting || self.tasks.steam_ready) {
                    // Failure of a URI or secondary request doesn't end a live bootstrap.
                    self.launch_focused(&task);
                } else if self.pending_launch.contains_key(&task)
                    || (task == "steam" && !self.tasks.steam_ready)
                {
                    self.forget_run(&task)?;
                }
                if self.tasks.present(&task) {
                    self.inform(message);
                } else {
                    self.record_failure(&task, activity::Failure::Launch(message))?;
                }
            }
        }
        self.refresh_activity()?;
        if steam_refresh {
            self.refresh_steam_details()?;
            self.refresh_steam_update_view()?;
        }
        Ok(())
    }
    fn refresh_steam_update_view(&mut self) -> Result<()> {
        if matches!(
            self.pages.view(pages::UPDATES),
            Some(View::Updates(
                updater::Screen::Hub | updater::Screen::Steam | updater::Screen::RestartSteam(_)
            ))
        ) {
            self.render_page(pages::UPDATES)?;
        }
        Ok(())
    }
    pub(super) fn refresh_import(&mut self) -> Result<()> {
        if let Some(t) = self
            .focus
            .displayed_page()
            .filter(|a| a.role == Some(Role::Import))
        {
            if !self.has_internal_editor() && !self.control.keyboard.busy() {
                self.workflow.show_pending_failure(&t.task);
            }
            if let Some(p) = self
                .workflow
                .page(&t.task)
                .filter(|_| self.workflow.has_card(&t.task))
            {
                self.imports.attach(&t.task);
                self.present(Role::Import, View::Import(t.task), p);
            } else {
                self.go("home")?;
            }
        }
        Ok(())
    }
    pub(super) fn import_result(&mut self, items: Vec<Outcome>, requested: bool) -> Result<()> {
        self.apply_import_result(items, requested, None)
    }

    pub(super) fn import_reply(&mut self, id: &str, key: &str, items: Vec<Outcome>) -> Result<()> {
        self.apply_import_result(items, true, matches!(key, "back" | "park").then_some(id))
    }

    fn apply_import_result(
        &mut self,
        items: Vec<Outcome>,
        requested: bool,
        back: Option<&str>,
    ) -> Result<()> {
        // A byte counter never changes a page's controls or authorization.
        if let [Outcome::Progress(key)] = items.as_slice() {
            self.import_tile_progress(key);
            if self
                .focus
                .displayed_page()
                .is_some_and(|a| a.role == Some(Role::Import) && a.task == *key)
            {
                if let Some(header) = self.workflow.import_header(key) {
                    self.ui.emit(Role::Import, Event::ImportProgress(header));
                }
            }
            return Ok(());
        }
        self.move_guards
            .retain(|id, _| self.workflow.relocating(id));
        let mut refresh_notices = self.sync_import_views();
        let mut proxy = None;
        for item in items {
            match item {
                Outcome::ProxyEvidence(endpoint, connected) => proxy = Some((endpoint, connected)),
                Outcome::Inform(message) => self.inform(message),
                Outcome::Show(key)
                    if requested
                        && self
                            .focus
                            .active()
                            .is_none_or(|a| a.role != Some(Role::Import) || a.task != key) =>
                {
                    self.open_import_view(&key, false)?
                }
                Outcome::Progress(_) | Outcome::Show(_) => {}
                Outcome::Submitted(key) | Outcome::Resumed(key) => {
                    self.finish_import_request(&key, requested)?;
                    refresh_notices |= self.refresh_import_notice(&key)?;
                }
                Outcome::Dismiss(id) => {
                    self.refresh_task_notice(&id)?;
                    if (back == Some(id.as_str()) || self.workflow.submitted(&id))
                        && self.workflow.has_card(&id)
                        && self.focus.confirmed
                        && self.focus.active().is_some_and(|a| a.task == id)
                    {
                        self.back_from_app(Role::Import)?;
                    } else {
                        self.base_closed(&id)?;
                    }
                }
                Outcome::Notify(t) => {
                    let popup = !self.workflow.has_card(&t.id)
                        || self.focus.active().is_none_or(|a| a.task != t.id);
                    if let Some(toast) = self.notices.push_workflow(t) {
                        refresh_notices = true;
                        if popup {
                            self.toast(toast);
                        } else if self.overlays.live().is_some_and(|n| n.id == toast.id) {
                            self.hide_toast()?;
                        }
                    }
                }
                Outcome::ImportFailed(t) => {
                    if let Some(toast) = self.notices.push_import_failure(t) {
                        refresh_notices = true;
                        self.toast(toast);
                    }
                }
                Outcome::OpenPicker(purpose, path) => {
                    if let Some(task) = self.owner_task() {
                        self.network.forget_import(&task);
                        if let Some(step) = self.workflow.local_picker(&task) {
                            self.local_sources.expect(&task, step);
                        }
                    }
                    self.ui.emit(Role::Import, Event::Pick { purpose, path })
                }
                Outcome::Published(_) => self.reload()?,
            }
        }
        if refresh_notices {
            self.update_notices()?;
        }
        if self.refresh_import_tiles() {
            self.emit_library();
        }
        self.cards();
        self.refresh_import()?;
        if let Some((endpoint, connected)) = proxy {
            self.proxy_evidence(&endpoint, connected)?;
        }
        Ok(())
    }
    pub(super) fn open_saves(&mut self, game: &db::Record) -> Result<()> {
        if game.steam.is_some() {
            self.inform("Steam 游戏使用客户端管理的存档");
            return Ok(());
        }
        self.open_management(
            ManagementKind::Saves,
            Some(game.install.id),
            Some(View::Saves(game.id())),
        )
    }

    pub(super) fn save_result(&mut self, items: Vec<wdeck_archive_ui::Outcome>) -> Result<()> {
        use wdeck_archive_ui::Outcome as S;
        for item in items {
            match item {
                S::Page(owner, page) => {
                    if self.archive_visible(owner)
                        && self.archives.current_revision(owner, page.revision)
                    {
                        self.render_page(pages::SAVES)?;
                    }
                }
                S::Close(owner) => {
                    if self.archive_visible(owner) {
                        self.back_from_app(pages::SAVES)?;
                    }
                }
                S::SharedRestore {
                    owner,
                    revision,
                    id,
                    apply,
                } => {
                    self.shared_restore(owner, revision, id, apply)?;
                }
                S::SummaryChanged(install) => self.refresh_save_summary(install)?,
                S::Open(owner, path) => {
                    if self.archive_visible(owner) {
                        self.open_files(Some(path))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn refresh_save_summary(&mut self, install: uuid::Uuid) -> Result<()> {
        if !self.try_invalidate_save_usage(install)? {
            self.inform("暂时无法刷新存档用量");
        }
        let id = install.to_string();
        for role in [Role::App(ManagementKind::Game), Role::Shell] {
            if self.pages.view(role) == Some(View::Game(id.clone(), pages::GameTab::Info)) {
                self.render_page(role)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn frame_actor_desktop_changes_do_not_rebuild_the_game_library() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (signals, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, signals, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        // Capture the request without starting a desktop program.
        let (tx, requests) = bounded(8);
        core.run.requests = tx;
        let start = core.ui.content(Role::Home).unwrap();
        // A full rebuild would replace this synthetic import projection.
        core.monitor
            .home_imports
            .insert("pending".into(), Game::default());
        let entries = ["first", "second"].map(|id| wdeck_browse::DesktopApp {
            id: id.into(),
            title: id.into(),
            icon: String::new(),
            comment: String::new(),
            path: Default::default(),
        });
        core.work(workers::Update::Applications(entries.into(), None))?;
        core.show_in_frequent("second", true)?;
        assert!(core.set_preview_blur(":files", true).is_err());
        assert!(core.set_preview_blur(":gallery", true).is_err());
        core.set_preview_blur("second", true)?;
        let (apps, blurred) = core.home_applications();
        assert_eq!(apps[0].id, "second");
        assert!(apps[0].frequent && !apps[0].running && !apps[1].frequent);
        assert_eq!(blurred, ["second"]);
        assert_eq!(core.ui.content(Role::Home), Some(start + 3));

        core.application("second")?;
        assert!(matches!(requests.try_recv(), Ok(Start::Desktop(app, _,_)) if app.id == "second"));
        assert!(core.home_applications().0[0].running);
        let launched = core.ui.content(Role::Home).unwrap();
        assert_eq!(launched, start + 4);
        let run = crate::switch_tasks::DesktopRun {
            desktop_id: "second".into(),
            token: uuid::Uuid::new_v4(),
            members: vec![],
        };
        core.runtime(Update::DesktopRun {
            task: "app:second".into(),
            run: Some(run.clone()),
        })?;
        assert_eq!(core.ui.content(Role::Home), Some(launched));
        core.launch_focused("app:second");
        core.runtime(Update::Finished("app:second".into()))?;
        assert!(!core.home_applications().0[0].running);
        assert_eq!(core.ui.content(Role::Home), Some(launched + 1));
        core.runtime(Update::DesktopsRestored(vec![run]))?;
        assert!(core.home_applications().0[0].running);
        assert_eq!(core.ui.content(Role::Home), Some(launched + 2));
        assert!(core.monitor.home_imports.contains_key("pending"));
        core.library();
        assert!(!core.monitor.home_imports.contains_key("pending"));
        assert_eq!(core.ui.content(Role::Home), Some(launched + 3));

        // No stale menu can re-create a missing item or route Steam through GIO.
        assert!(core.show_in_frequent(STEAM_APP_ID, false).is_err());
        core.work(workers::Update::Applications(vec![], Some("icon".into())))?;
        assert!(core.show_in_frequent("second", false).is_err());
        assert!(core.application(STEAM_APP_ID).is_err());
        assert!(requests.is_empty());
        let (apps, _) = core.home_applications();
        assert_eq!(apps.len(), 1);
        assert!(apps[0].frequent && apps[0].id == STEAM_APP_ID);
        core.show_in_frequent(STEAM_APP_ID, false)?;
        core.work(workers::Update::Applications(vec![], None))?;
        assert!(core.home_applications().0.is_empty());
        core.work(workers::Update::Applications(vec![], Some("new".into())))?;
        let (apps, _) = core.home_applications();
        assert!(!apps[0].frequent);
        assert_eq!(apps[0].icon, "new");
        Ok(())
    }

    fn target(window: u32) -> focus::Target {
        focus::Target {
            task: "sample".into(),
            role: None,
            window,
            app_id: 42,
        }
    }
    #[test]
    fn a_short_lived_splash_does_not_trigger_or_accelerate_the_handoff() {
        let mut g = LaunchGate::default();
        let base = Instant::now();
        let at = |ms| base + Duration::from_millis(ms);
        assert_eq!(g.observe(Some(target(2)), at(0)), LaunchDecision::Wait);
        assert_eq!(g.observe(None, at(50)), LaunchDecision::Wait);
        assert!(g.next_check(at(50)).is_none());
        assert_eq!(g.observe(Some(target(2)), at(60)), LaunchDecision::Wait);
        assert_eq!(g.observe(Some(target(3)), at(155)), LaunchDecision::Wait);
        assert_eq!(g.observe(Some(target(3)), at(245)), LaunchDecision::Wait);
        assert_eq!(g.observe(Some(target(3)), at(255)), LaunchDecision::Focus);
    }
    #[test]
    fn a_reopened_wait_cannot_switch_to_a_replacement_splash() {
        let mut gate = LaunchGate::default();
        let now = Instant::now();
        let first = target(10);
        let replacement = target(11);
        assert_eq!(gate.observe(Some(first.clone()), now), LaunchDecision::Wait);
        assert!(!gate.ready(Some(&first), now));
        let stable = now + Duration::from_millis(100);
        assert!(gate.ready(Some(&first), stable));
        assert!(!gate.ready(Some(&replacement), stable));
        assert_eq!(
            gate.observe(Some(replacement.clone()), stable),
            LaunchDecision::Wait
        );
        assert!(!gate.ready(Some(&first), stable));
        assert!(!gate.ready(Some(&replacement), stable));
        assert!(gate.ready(Some(&replacement), stable + Duration::from_millis(100)));
    }

    #[test]
    fn background_steam_notice_requires_a_new_dialog_the_task_action_opens() {
        let mut tasks = Tasks::default();
        tasks.steam_ready = true;
        let window = platform::WindowInfo {
            window: 10,
            pid: 4,
            start_time: Some(6),
            lifetime: 0,
            pid_verified: true,
            transient_for: None,
            kind: platform::WindowKind::Normal,
            override_redirect: false,
            modal: false,
            app_id: 769,
            class: String::new(),
            title: String::new(),
            mapped: true,
            overlay: false,
            supports_delete: true,
        };
        tasks.bind("steam", Some(window.app_id));
        tasks.groups.insert(
            "steam".into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: window.pid,
                start_ticks: window.start_time.unwrap(),
            }],
        );
        let old = platform::WindowInfo {
            window: 20,
            kind: platform::WindowKind::Dialog,
            ..window.clone()
        };
        tasks.windows = vec![window.clone(), old];
        let mut launch = SteamLaunch::new(&tasks);
        assert_eq!(launch.pending_dialog(&tasks, true, true), None);
        let prompt = platform::WindowInfo {
            window: 11,
            modal: true,
            ..window.clone()
        };
        tasks.windows.push(prompt.clone());
        assert_eq!(launch.pending_dialog(&tasks, true, true), None);
        // Override-redirect dialogs are not selectable task windows.
        tasks.windows[1].override_redirect = true;
        assert_eq!(tasks.target("steam", |_| false).unwrap().window, 11);
        assert_eq!(launch.pending_dialog(&tasks, false, true), Some(11));
        assert!(!launch.prompt_seen);
        assert_eq!(
            launch.pending_dialog(&tasks, true, true),
            Some(prompt.window)
        );
        tasks.windows.remove(1);
        assert_eq!(launch.pending_dialog(&tasks, true, false), None);
        assert_eq!(launch.pending_dialog(&tasks, false, false), None);
        assert_eq!(
            launch.pending_dialog(&tasks, false, true),
            Some(prompt.window)
        );
        launch.prompt_seen = true;
        assert_eq!(launch.pending_dialog(&tasks, false, true), None);
        assert_eq!(
            launch.pending_dialog(&tasks, true, true),
            Some(prompt.window)
        );
        assert_eq!(
            tasks.target("steam", |_| false).unwrap().window,
            prompt.window
        );

        tasks.windows.push(platform::WindowInfo {
            window: 12,
            ..prompt
        });
        assert_eq!(launch.pending_dialog(&tasks, true, true), None);
        tasks.windows[1].pid_verified = false;
        assert_eq!(launch.pending_dialog(&tasks, true, true), Some(12));
        tasks.windows[2].app_id = 0;
        assert_eq!(launch.pending_dialog(&tasks, true, true), None);
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn frame_actor_only_hands_a_waiting_dispatched_game_to_its_verified_steam_dialog() -> Result<()>
    {
        ensure!(enabled("WD_ISOLATED"));
        let temp = tempfile::tempdir()?;
        let (signals, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, signals, updates)?;
        pages::present_actor(&mut core, Role::Home)?;
        let home = core.focus.base().unwrap().clone();
        let identity = core.ui.fixture_window(Role::Home, home.window);
        let home_window = platform::WindowInfo {
            window: home.window,
            app_id: home.app_id,
            pid: identity.pid,
            start_time: Some(identity.start_ticks),
            ..tasks::tests::window()
        };
        let steam = platform::WindowInfo {
            app_id: 769,
            ..tasks::tests::window()
        };
        let dialog = platform::WindowInfo {
            window: steam.window + 1,
            kind: platform::WindowKind::Dialog,
            ..steam.clone()
        };
        core.tasks.bind("steam", Some(steam.app_id));
        core.tasks.steam_ready = true;
        core.tasks.groups.insert(
            "steam".into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: steam.pid,
                start_ticks: steam.start_time.unwrap(),
            }],
        );
        core.tasks.windows = vec![home_window, steam.clone(), dialog.clone()];
        let game = tasks::tests::steam_record();
        let id = game.id();
        core.games.push(game);
        core.pending_launch.insert(id.clone(), Instant::now());
        core.monitor
            .game_launches
            .insert(id.clone(), GameLaunch::for_steam(&core.tasks));
        assert!(core.show_launch_card(&id, Some("等待")));
        // The dialog pre-dates the launch. Inventory alone must not activate it.
        core.managed = true;
        core.focus.compositor = 8;
        let request = platform::Activation {
            generation: core.focus.compositor,
            base: home.window,
            app_id: home.app_id,
            window: dialog.window,
        };
        let activate = |core: &mut Core, request| {
            core.display(platform::Event::ActivationRequested {
                request,
                windows: core.tasks.windows.clone(),
            })
        };
        activate(&mut core, request)?;
        assert!(core.focus.confirmed, "URI has not been dispatched");
        core.dispatched.insert(id.clone());
        core.display(platform::Event::Windows(core.tasks.windows.clone()))?;
        assert!(core.focus.confirmed);
        activate(
            &mut core,
            platform::Activation {
                window: steam.window,
                ..request
            },
        )?;
        assert!(core.focus.confirmed, "ordinary Steam window");
        activate(
            &mut core,
            platform::Activation {
                generation: 7,
                ..request
            },
        )?;
        assert!(core.focus.confirmed, "stale request");
        core.tasks.windows.push(platform::WindowInfo {
            window: dialog.window + 1,
            ..dialog.clone()
        });
        activate(&mut core, request)?;
        assert!(core.focus.confirmed, "ambiguous dialogs");
        core.tasks.windows.pop();
        core.tasks.groups.insert(
            id.clone(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: steam.pid + 1,
                start_ticks: steam.start_time.unwrap(),
            }],
        );
        core.tasks.windows.push(platform::WindowInfo {
            window: dialog.window + 1,
            pid: steam.pid + 1,
            app_id: 42,
            ..steam.clone()
        });
        activate(&mut core, request)?;
        assert!(
            core.focus.confirmed,
            "game already visible, even before stabilization"
        );
        core.tasks.windows.pop();
        core.clear_launch_card(&id);
        activate(&mut core, request)?;
        assert!(core.focus.confirmed, "left the waiting screen");
        assert!(core.show_launch_card(&id, Some("等待")));
        activate(&mut core, request)?;
        assert_eq!(
            core.focus.target.as_ref().unwrap().base.window,
            dialog.window
        );
        assert_eq!(core.focus.phase, focus::Phase::Release);
        assert!(core.pending_launch.contains_key(&id) && core.dispatched.contains(&id));
        assert!(core.monitor.game_launches.contains_key(&id));
        Ok(())
    }

    #[test]
    fn a_failing_program_has_a_bounded_automatic_handoff_budget() {
        let mut g = LaunchGate::default();
        let mut now = Instant::now();
        for xid in 2..5 {
            let t = target(xid);
            assert_eq!(g.observe(Some(t.clone()), now), LaunchDecision::Wait);
            now += Duration::from_millis(110);
            assert_eq!(g.observe(Some(t.clone()), now), LaunchDecision::Focus);
            g.failed(&t);
        }
        assert_eq!(g.observe(Some(target(5)), now), LaunchDecision::Notify);
        assert!(g.next_check(now).is_none());
    }
}
