use super::*;
use crate::pages::View;
use run::{Start, Update};
use wdeck_workflow::Outcome;

impl Core {
    pub(super) fn game(&self, key: &str) -> Result<db::Record> {
        self.games
            .iter()
            .find(|r| r.id() == key)
            .cloned()
            .context("missing game")
    }
    pub(super) fn library(&self) {
        let games = self
            .games
            .iter()
            .map(|r| r.game(self.tasks.present(&r.id())))
            .collect();
        let mut apps: Vec<_> = self
            .apps
            .iter()
            .map(|a| Application {
                id: a.id.clone(),
                title: a.title.clone(),
                icon: a.icon.clone(),
                summary: a.comment.clone(),
                pinned: self.pins.contains(&a.id),
                running: self.tasks.present(&format!("app:{}", a.id)),
            })
            .collect();
        apps.sort_by_key(|a| !a.pinned);
        self.ui.emit(Role::Home, Event::Library { games, apps });
    }
    pub(super) fn protect_roots(&mut self) -> Result<()> {
        let mut roots = self.steam_roots.clone();
        roots.extend([
            self.paths.data.clone(),
            self.paths.runtime.clone(),
            self.paths.home.join(".local/share/Steam"),
            self.paths.home.join(".steam"),
        ]);
        roots.extend(self.games.iter().map(|r| r.install.root.clone()));
        self.workflow.set_protected_roots(roots)
    }
    pub(super) fn reload(&mut self) -> Result<()> {
        self.games = db::list(&self.db)?;
        self.protect_roots()?;
        self.library();
        self.cards();
        Ok(())
    }
    pub(super) fn save_game(&mut self, r: &db::Record) -> Result<()> {
        db::save(&self.db, r)?;
        self.reload()
    }
    pub(super) fn mark_played(&mut self, id: &str) -> Result<()> {
        if let Ok(mut r) = self.game(id) {
            if self.played.insert(id.into()) {
                r.last_played = db::now();
                self.save_game(&r)?;
            }
        }
        Ok(())
    }
    pub(super) fn card_list(&self) -> Vec<Card> {
        let mut list = vec![Card {
            id: "home".into(),
            title: "主页".into(),
            subtitle: "wDeck".into(),
            ..Card::default()
        }];
        if self.known_task("files") {
            list.push(Card {
                id: "files".into(),
                title: "文件管理".into(),
                subtitle: "文件和存储".into(),
                close_label: "关闭".into(),
                ..Default::default()
            });
        }
        list.extend(self.workflow.cards());
        list.extend(
            self.tasks
                .cards(&self.games, &self.apps, |w, p| self.ui.owns(w, p)),
        );
        let task = self.owner_task();
        for c in &mut list {
            c.foreground = Some(&c.id) == task.as_ref();
        }
        list[1..].sort_by_key(|c| {
            (
                self.focus
                    .history
                    .iter()
                    .position(|x| x == &c.id)
                    .unwrap_or(usize::MAX),
                c.id.clone(),
            )
        });
        list
    }
    pub(super) fn cards(&self) {
        if self.ui.alive(Role::Switcher) {
            self.ui.emit(Role::Switcher, Event::Tasks(self.card_list()));
        }
    }
    pub(super) fn close(&mut self, task: &str) -> Result<()> {
        if !self
            .card_list()
            .iter()
            .any(|c| c.id == task && !c.close_label.is_empty())
        {
            return Ok(());
        }
        match task {
            "steam" => {
                self.run
                    .requests
                    .try_send(Start::ShutdownSteam {
                        busy: !self.tasks.steam_games.is_empty(),
                    })
                    .map_err(|_| anyhow::anyhow!("launch queue full"))?;
                self.inform("已请求正常退出 Steam");
            }
            "files" => {
                self.focus.forget(task);
                self.pending_files = None;
                if self.owner_task().as_deref() == Some("files") {
                    self.remove_after.insert(Role::Files);
                    self.go("home")?;
                } else {
                    self.ui.remove(Role::Files);
                    self.last_scene.remove(&Role::Files);
                }
            }
            k if k.starts_with("import:") => {
                let outcomes = self.workflow.cancel(&self.db, k)?;
                self.import_result(outcomes, true)?;
            }
            _ => {
                if let Some(w) = self.tasks.owned_window(task).filter(|w| w.supports_delete) {
                    let close = platform::Command::Close {
                        window: w.window,
                        pid: w.pid,
                    };
                    // Keep an already foreground game visible for a save dialog.
                    // Never refocus the window after asking it to disappear.
                    if self.owner_task().as_deref() == Some(task) {
                        self.resume()?;
                        self.control.close_after_focus = Some((self.focus.epoch, close));
                    } else {
                        self.services.display.send(close)?;
                    }
                }
            }
        }
        self.cards();
        Ok(())
    }
    fn launch(&mut self, id: &str, action: Start, app: Option<u32>) -> Result<()> {
        let install_request = matches!(
            action,
            Start::Steam {
                installed: false,
                ..
            }
        );
        let already_open = self.known_task(id);
        if self.tasks.present(id) && !install_request {
            if already_open {
                return self.go(id);
            }
            if id != "steam" {
                self.inform("正在等待应用窗口");
                return Ok(());
            }
        }
        if self.pending_backups.contains(id) {
            self.inform("正在备份存档，完成后即可再次启动");
            return Ok(());
        }
        if self
            .pending_launch
            .keys()
            .any(|id| id == "steam" || self.game(id).is_ok_and(|r| r.steam.is_some()))
            && matches!(&action, Start::Steam { .. } | Start::Client)
        {
            self.inform("请等待当前启动任务完成");
            return Ok(());
        }
        self.run
            .requests
            .try_send(action)
            .map_err(|_| anyhow::anyhow!("launch queue full"))?;
        self.tasks.bind(id, app);
        self.tasks.groups.entry(id.into()).or_default();
        if already_open {
            return self.go(id);
        }
        self.pending_launch.insert(id.into(), Instant::now());
        self.launching = Some(id.into());
        self.library();
        self.cards();
        self.inform("正在启动…");
        Ok(())
    }
    pub(super) fn steam(&mut self) -> Result<()> {
        self.launch("steam", Start::Client, Some(769))
    }
    pub(super) fn application(&mut self, id: &str, pin: bool) -> Result<()> {
        let app = self
            .apps
            .iter()
            .find(|x| x.id == id)
            .context("absent application")?
            .clone();
        if pin {
            if !self.pins.remove(id) {
                self.pins.insert(id.into());
            }
            db::set(&self.db, "pins", &self.pins)?;
            self.library();
            Ok(())
        } else {
            self.launch(&format!("app:{id}"), Start::Desktop(app), None)
        }
    }
    pub(super) fn game_action(&mut self, id: &str, action: GameAction) -> Result<()> {
        let mut r = self.game(id)?;
        let home = Role::Home;
        match action {
            GameAction::Play => {
                if self.known_task(id) {
                    return self.go(id);
                }
                if let Some(app) = r.steam.clone() {
                    if !r.available {
                        self.launch(
                            "steam",
                            Start::Steam {
                                app,
                                installed: false,
                            },
                            Some(769),
                        )?;
                    } else {
                        self.launch(
                            id,
                            Start::Steam {
                                app: app.clone(),
                                installed: true,
                            },
                            app.parse().ok(),
                        )?;
                    }
                } else {
                    if r.install.runner == Runner::Proton && r.options.runtime.is_none() {
                        if let Some(f) = &self.control.fingerprint {
                            r.options.runtime = Some(f.clone());
                            self.save_game(&r)?;
                        }
                    }
                    let policy = wdeck_archive_ui::policy(&self.db, r.install.id)?;
                    self.launch(id, Start::Game(Box::new(r), policy), None)?;
                }
            }
            GameAction::Details => self.push(home, View::Details(id.into()))?,
            GameAction::Profile => self.push(home, View::Layout(Some(id.into())))?,
            GameAction::Saves if r.steam.is_none() => self.push(home, View::Saves(id.into()))?,
            GameAction::Saves => self.inform("Steam 游戏使用客户端管理的存档"),
            GameAction::Favorite => {
                r.favorite = !r.favorite;
                self.save_game(&r)?;
            }
            GameAction::Metadata => {
                let out = self.workflow.edit(&self.db, r.install)?;
                self.import_result(out, true)?;
            }
            GameAction::Settings => self.push(home, View::Game(id.into()))?,
            GameAction::Remove if self.tasks.present(id) => self.inform("请先退出游戏"),
            GameAction::Remove if self.workflow.editing(&r.install.id) => {
                self.inform("请先结束资料编辑")
            }
            GameAction::Remove => self.push(home, View::Remove(id.into()))?,
            GameAction::Restore => {
                r.hidden = false;
                self.save_game(&r)?;
            }
        }
        Ok(())
    }
    pub(super) fn find_launch(&mut self) -> Result<()> {
        let ready = self
            .pending_launch
            .keys()
            .filter(|k| self.known_task(k))
            .cloned()
            .collect::<Vec<_>>();
        for id in ready {
            self.pending_launch.remove(&id);
            if self.launching.as_ref() != Some(&id) {
                continue;
            }
            if self.known_task(&id) {
                self.launching = None;
                if self
                    .focus
                    .current
                    .as_ref()
                    .is_some_and(|s| s.layer.is_none() && s.base.role == Some(Role::Home))
                {
                    self.go(&id)?;
                } else if self.owner_task().as_ref() != Some(&id) {
                    self.banner(Toast {
                        id,
                        title: "应用已就绪".into(),
                        body: "按 Home 查看".into(),
                        ..Default::default()
                    });
                }
            }
        }
        Ok(())
    }
    pub(super) fn expire_launches(&mut self) -> Result<()> {
        let expired = self
            .pending_launch
            .iter()
            .filter(|(_, t)| t.elapsed() >= Duration::from_secs(90))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in expired {
            self.pending_launch.remove(&id);
            if self.launching.as_ref() == Some(&id) {
                self.launching = None;
            }
            if self.tasks.groups.get(&id).is_some_and(|g| g.is_empty())
                && !self.tasks.steam_games.contains(&id)
            {
                self.forget_run(&id)?;
                self.inform("启动超时，未发现正在运行的应用");
            } else {
                self.inform("应用仍在运行，尚未发现窗口");
            }
        }
        Ok(())
    }
    fn forget_run(&mut self, id: &str) -> Result<()> {
        if self.launching.as_deref() == Some(id) {
            self.launching = None;
        }
        self.pending_launch.remove(id);
        self.focus.forget(id);
        self.tasks.remove(id);
        self.played.remove(id);
        self.pages.changed_launch.remove(id);
        if self.tasks.install(id).is_some() {
            let _ = self.layouts.clear_temporary(Some(id));
        }
        if self.owner_task().as_deref() == Some(id)
            || self
                .focus
                .target
                .as_ref()
                .is_some_and(|s| s.base.task == id)
        {
            self.go("home")?;
        }
        self.library();
        self.cards();
        Ok(())
    }
    pub(super) fn runtime(&mut self, event: Update) -> Result<()> {
        match event {
            Update::Processes(id, list) => {
                self.tasks.groups.insert(id, list);
                self.find_launch()?;
                self.cards();
            }
            Update::Finished(id) => {
                if id == "steam" {
                    self.tasks.steam_ready = false;
                    for key in std::mem::take(&mut self.tasks.steam_games) {
                        self.forget_run(&key)?;
                    }
                    self.workers.queue(Work::Scan);
                } else if self.game(&id).is_ok_and(|r| r.steam.is_none()) {
                    self.pending_backups.insert(id.clone());
                }
                self.forget_run(&id)?;
            }
            Update::Steam {
                ready,
                clients,
                games,
            } => {
                let present = self.tasks.present("steam");
                let before = self.tasks.steam_games.clone();
                let mut fresh = HashSet::new();
                self.tasks.steam_ready = ready;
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
                self.find_launch()?;
                self.cards();
                if !present || before != self.tasks.steam_games {
                    self.library();
                }
            }
            Update::Backup { task, failed } => {
                self.pending_backups.remove(&task);
                if failed {
                    self.banner(Toast {
                        id: task,
                        title: "存档备份未完成".into(),
                        body: "请检查游戏的存档目录和可用空间".into(),
                        ..Default::default()
                    });
                }
            }
            Update::Error(task, message) => {
                if self.pending_launch.contains_key(&task)
                    || (task == "steam" && !self.tasks.steam_ready)
                {
                    self.forget_run(&task)?;
                }
                self.inform(message);
            }
        }
        Ok(())
    }
    pub(super) fn refresh_import(&mut self) -> Result<()> {
        if let Some(t) = self.focus.active().filter(|a| a.role == Some(Role::Import)) {
            if let Some(p) = self.workflow.page(&t.task) {
                self.present(Role::Import, View::Import(t.task), p);
            } else {
                self.go("home")?;
            }
        }
        Ok(())
    }
    pub(super) fn import_result(&mut self, items: Vec<Outcome>, requested: bool) -> Result<()> {
        for item in items {
            match item {
                Outcome::Show(key) if requested => self.go(&key)?,
                Outcome::Show(_) => {}
                Outcome::Dismiss(id) => {
                    if !self.known_task(&id) {
                        self.focus.forget(&id);
                    }
                    if self.owner_task().as_ref() == Some(&id) {
                        self.go("home")?;
                    }
                }
                Outcome::Notify(t) => {
                    if self.focus.active().is_none_or(|a| a.task != t.id) {
                        self.banner(t);
                    }
                }
                Outcome::OpenPicker(purpose, path) => {
                    self.ui.emit(Role::Import, Event::Pick { purpose, path })
                }
                Outcome::Published(install) => {
                    self.reload()?;
                    if self
                        .focus
                        .active()
                        .is_none_or(|t| t.role != Some(Role::Import))
                    {
                        self.banner(Toast {
                            id: "home".into(),
                            title: "游戏已加入库".into(),
                            body: install.name,
                            ..Default::default()
                        });
                    }
                }
            }
        }
        self.cards();
        self.refresh_import()
    }
    pub(super) fn save_result(&mut self, items: Vec<wdeck_archive_ui::Outcome>) -> Result<()> {
        use wdeck_archive_ui::Outcome as S;
        for item in items {
            match item {
                S::Page(page) => {
                    if let Some(view @ View::Saves(_)) = self.pages.view(Role::Home) {
                        self.present(Role::Home, view, page);
                    }
                }
                S::Close => {
                    if matches!(self.pages.view(Role::Home), Some(View::Saves(_))) {
                        self.pop(Role::Home)?;
                    }
                }
                S::Notify(t) => self.banner(t),
            }
        }
        Ok(())
    }
}
