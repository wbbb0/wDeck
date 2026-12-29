//! Local capabilities and explicit per-installation runtime adoption.
use super::*;
use wdeck_launcher::{RuntimeChoice, RuntimeDiagnostic, RuntimeFingerprint};

const PER_PAGE: usize = 20;
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Review {
    id: String,
    before: Option<RuntimeFingerprint>,
    position: u64,
    selected: Option<(RuntimeChoice, RuntimeFingerprint)>,
    checked_root: Option<wdeck_launcher::SteamRoot>,
    checking: Option<(u64, u64)>,
    intent: Option<uuid::Uuid>,
}
impl Review {
    pub(super) fn install(&self) -> Option<uuid::Uuid> {
        uuid::Uuid::parse_str(&self.id).ok()
    }

    pub(crate) fn launches(&self, install: uuid::Uuid, intent: uuid::Uuid) -> bool {
        self.install() == Some(install) && self.intent == Some(intent)
    }

    pub(super) fn covered(&mut self) {
        self.checking = None;
    }

    pub(super) fn retire_stale_check(&mut self, epoch: u64) {
        if self.checking.is_some_and(|(_, issued)| issued != epoch) {
            self.covered();
        }
    }
    fn applies(&self, game: &db::Record) -> bool {
        game.id() == self.id
            && !game.hidden
            && game.steam.is_none()
            && game.install.runner == Runner::Proton
            && game.install.position_version == self.position
            && game.options.runtime == self.before
    }

    fn matches(&self, game: &db::Record, live: &RuntimeDiagnostic) -> bool {
        self.applies(game)
            && self.selected.as_ref().is_some_and(|(choice, fingerprint)| {
                self.before.as_ref() != Some(fingerprint)
                    && live
                        .candidate(*choice)
                        .and_then(|candidate| candidate.availability.as_ref().ok())
                        == Some(fingerprint)
            })
    }
}
fn affected<'a>(
    games: &'a [db::Record],
    current: &'a RuntimeDiagnostic,
) -> impl Iterator<Item = &'a db::Record> {
    games.iter().filter(move |g| {
        g.install.runner == Runner::Proton
            && g.steam.is_none()
            && g.options
                .runtime
                .as_ref()
                .is_some_and(|old| current.exact(old).is_none())
    })
}

fn choice_key(choice: RuntimeChoice) -> &'static str {
    match choice {
        RuntimeChoice::ArmadaProton11 => "proton-armada",
        RuntimeChoice::GamescopeProton10 => "proton-10",
        RuntimeChoice::GamescopeProton11 => "proton-11",
    }
}

fn candidate_fields(
    page: &mut Page,
    current: &RuntimeDiagnostic,
    before: Option<&RuntimeFingerprint>,
    selectable: bool,
) {
    for candidate in &current.candidates {
        let row = Field::new(choice_key(candidate.choice), candidate.choice.label());
        let row = match &candidate.availability {
            Ok(fingerprint) => row
                .value(version(fingerprint))
                .note(if before == Some(fingerprint) {
                    "这款游戏当前使用"
                } else if current.recommended == Some(candidate.choice) {
                    "建议使用"
                } else {
                    "可选"
                })
                .off(selectable && before == Some(fingerprint)),
            Err(problem) => row
                .value("尚不可用")
                .note(problem.message())
                .off(selectable),
        };
        page.push(if selectable { row } else { row.readonly() });
    }
}

fn version(value: &RuntimeFingerprint) -> String {
    format!(
        "Proton {} · Runtime {}",
        value.proton_build, value.runtime_build
    )
}

/// A later task can cover a review on the same stack. Retire only its
/// original ticket. A covered page must require a fresh confirmation.
fn finish_check<'a>(
    stack: impl IntoIterator<Item = &'a mut View>,
    ticket: u64,
) -> Option<(Box<Review>, u64)> {
    let mut views = stack.into_iter().peekable();
    while let Some(view) = views.next() {
        if let View::Runtime(review) = view {
            if let Some((pending, epoch)) = review.checking {
                if pending == ticket {
                    review.checking = None;
                    return views.peek().is_none().then(|| (review.clone(), epoch));
                }
            }
        }
    }
    None
}

impl Core {
    pub(super) fn runtime_fields(&self, page: &mut Page) {
        let runtime = &self.control.runtime;
        let count = affected(&self.games, &runtime.installs).count();
        let note = if runtime.recommended().is_none() {
            runtime.unavailable()
        } else if count > 0 {
            "部分游戏的运行器已变化，请按游戏确认"
        } else {
            "已绑定游戏的运行器均可用"
        };
        page.push(
            Field::new("updates.games", "Proton 兼容性")
                .section("运行环境")
                .value(format!("{count} 项"))
                .note(note),
        );
        if wdeck_launcher::gamescope_x86() {
            candidate_fields(page, &runtime.installs, None, false);
        } else if let Some(f) = runtime.recommended() {
            page.push(
                Field::new("runtime.proton", "Proton")
                    .value(&f.proton_build)
                    .readonly(),
            );
            page.push(
                Field::new("runtime.linux", "Steam Linux Runtime")
                    .value(&f.runtime_build)
                    .readonly(),
            );
        }
        page.push(
            Field::new("updates.check", "重新检查运行器")
                .note("只检查本机安装")
                .unavailable_if(self.monitor.catalog.busy(), "正在检查"),
        );
    }
    pub(super) fn scan_runtimes(&mut self) {
        if !self
            .monitor
            .catalog
            .start(|| self.workers.queue(Work::ManualScan))
        {
            self.inform("请等待当前检查完成");
        }
    }
    pub(super) fn diagnostics(&self) -> Page {
        let available = |yes: bool| if yes { "可用" } else { "未检测到" };
        let limits = self
            .control
            .capabilities
            .frame_limits
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" / ");
        let failures = self.activity.len();
        let mut p = Page::new("diagnostics", "本机诊断摘要").note("本次会话 · 仅在本机显示");
        for (k, label, value) in [
            (
                "mode",
                "运行模式",
                if self.managed {
                    "掌机会话"
                } else {
                    "预览"
                }
                .to_owned(),
            ),
            (
                "notices",
                "系统通知",
                available(self.notices.owned()).to_owned(),
            ),
            (
                "touch",
                "副屏",
                available(self.ui.alive(Role::Bottom)).to_owned(),
            ),
            (
                "profiles",
                "性能预设",
                available(!self.control.capabilities.profiles.is_empty()).to_owned(),
            ),
            (
                "scale",
                "渲染比例",
                available(self.control.nested.render_size).to_owned(),
            ),
            (
                "limits",
                "帧率上限",
                if limits.is_empty() {
                    "未检测到".into()
                } else {
                    limits
                },
            ),
            ("virtual", "额外虚拟手柄", "未启用".to_owned()),
            (
                "runtime",
                "Proton 与运行环境",
                available(self.control.runtime.recommended().is_some()).to_owned(),
            ),
            ("failures", "启动与存档检查异常", format!("{failures} 次")),
            (
                "home",
                "近期主页重启",
                self.monitor.home_failures.len().to_string(),
            ),
            (
                "input",
                "近期输入服务重启",
                self.monitor.input_failures.len().to_string(),
            ),
        ] {
            if k != "touch" || wdeck_device::has_bottom_panel() {
                p.push(Field::new(k, label).value(value).readonly());
            }
        }
        p.push(Field::new("storage", "游戏库管理").glyph("storage"));
        p.push(Field::new("display", "显示").glyph("sun"));
        p
    }
    pub(super) fn runtime_list(&self, n: usize) -> Page {
        let runtime = &self.control.runtime;
        let target = runtime.recommended();
        let matches = affected(&self.games, &runtime.installs).collect::<Vec<_>>();
        let total = matches.len();
        let n = n.min(total.saturating_sub(1) / PER_PAGE);
        let mut page = Page::new("updates.runtimes", "Proton 兼容性")
            .note(target.map_or_else(|| runtime.unavailable().into(), version));
        if total == 0 {
            page.push(Field::new("ready", "暂无需要确认的游戏").readonly());
        }
        for g in matches.iter().skip(n * PER_PAGE).take(PER_PAGE) {
            let label = g.options.runtime.as_ref().map(version).unwrap_or_default();
            page.push(
                Field::new(format!("runtime:{}", g.id()), &g.install.name)
                    .note(label)
                    .unavailable_if(
                        target.is_none() && !wdeck_launcher::gamescope_x86(),
                        "未找到新运行器",
                    )
                    .unavailable_if(g.hidden, "已隐藏，请在游戏库中恢复后查看"),
            );
        }
        if total > PER_PAGE {
            page.push(
                Field::new("position", "页码")
                    .value(format!("{} / {}", n + 1, total.div_ceil(PER_PAGE)))
                    .readonly(),
            );
            page.push(Field::new("prev", "上一页").off(n == 0));
            page.push(Field::new("next", "下一页").off((n + 1) * PER_PAGE >= total));
        }
        page
    }
    pub(super) fn runtime_list_action(&mut self, role: Role, n: usize, key: &str) -> Result<()> {
        if role != UPDATES {
            return Ok(());
        }
        if let Some(id) = key.strip_prefix("runtime:") {
            let current = affected(&self.games, &self.control.runtime.installs)
                .find(|game| game.id() == id && !game.hidden)
                .cloned();
            let Some(game) = current else {
                return self.render_page(role);
            };
            return self.start_review(role, &game);
        }
        let total = affected(&self.games, &self.control.runtime.installs).count();
        let actual = n.min(total.saturating_sub(1) / PER_PAGE);
        let next = match key {
            "prev" => actual.saturating_sub(1),
            "next" => (actual + 1).min(total.saturating_sub(1) / PER_PAGE),
            _ => return Ok(()),
        };
        if let Some(View::Runtimes(page)) = self.pages.view_mut(role) {
            *page = next;
        }
        self.render_page(role)
    }
    pub(crate) fn start_review(&mut self, role: Role, game: &db::Record) -> Result<()> {
        self.open_runtime_review(role, game, None)
    }

    pub(crate) fn review_before_play(
        &mut self,
        install: uuid::Uuid,
        intent: uuid::Uuid,
    ) -> Result<()> {
        let game = self.game(&install.to_string())?;
        self.open_runtime_review(Role::Home, &game, Some(intent))
    }

    fn open_runtime_review(
        &mut self,
        role: Role,
        game: &db::Record,
        intent: Option<uuid::Uuid>,
    ) -> Result<()> {
        let runtime = &self.control.runtime;
        let mut review = Review {
            id: game.id(),
            before: game.options.runtime.clone(),
            position: game.install.position_version,
            selected: None,
            checked_root: None,
            checking: None,
            intent,
        };
        if !review.applies(game) {
            return self.render_page(role);
        }
        if !wdeck_launcher::gamescope_x86() {
            let Some(item) = runtime.installs.recommended() else {
                self.inform(runtime.unavailable());
                return Ok(());
            };
            review.selected = item
                .availability
                .as_ref()
                .ok()
                .map(|value| (item.choice, value.clone()));
            if !review.matches(game, &runtime.installs) {
                return self.render_page(role);
            }
        } else if !self.monitor.catalog.busy() && runtime.installs.candidates.is_empty() {
            self.workers.queue(Work::Scan);
        }
        let view = View::Runtime(Box::new(review));
        if role == GAME
            && self.management_install(role) == Some(game.install.id)
            && intent.is_none()
        {
            return self.push(role, view);
        }
        self.open_game_view(game.install.id, view)
    }

    pub(crate) fn cancel_runtime_review(&mut self, review: &Review) {
        if let (Some(install), Some(intent)) = (review.install(), review.intent) {
            self.cancel_launch_step(install, intent, crate::library::intent::Step::Runtime);
        }
    }
    fn review_permitted(&self, review: &Review) -> bool {
        let Ok(game) = self.game(&review.id) else {
            return false;
        };
        review.matches(&game, &self.control.runtime.installs)
            && (!wdeck_launcher::gamescope_x86()
                || (review.checked_root.is_some()
                    && self
                        .control
                        .runtime
                        .steam
                        .as_ref()
                        .and_then(|state| state.ready())
                        == review.checked_root.as_ref()))
            && self.launch_step_available(&game)
    }
    pub(super) fn review_page(&self, review: &Review) -> Page {
        let game = self.game(&review.id).ok();
        let name = game
            .as_ref()
            .map(|game| game.install.name.as_str())
            .unwrap_or_default();
        let Some((choice, candidate)) = &review.selected else {
            let runtime = &self.control.runtime;
            let mut page = Page::new("runtime.choose", "为游戏选择 Proton").note(name);
            if let Some(previous) = &review.before {
                page.push(
                    Field::new("current", "已确认版本")
                        .value(version(previous))
                        .readonly(),
                );
            }
            if runtime.recommended().is_none() {
                page.error = runtime.unavailable().into();
            }
            if game.as_ref().is_some_and(|game| review.applies(game)) {
                candidate_fields(&mut page, &runtime.installs, review.before.as_ref(), true);
            } else {
                page.error = "游戏资料已变化，请重新打开此页".into();
            }
            page.push(
                Field::new("rescan", "重新检查运行器")
                    .unavailable_if(self.monitor.catalog.busy(), "正在检查"),
            );
            return page;
        };
        let before = review
            .before
            .as_ref()
            .map_or_else(|| "首次选择".into(), version);
        let mut page = Page::new("runtime.confirm", "为这款游戏使用此运行器？")
            .style(Style::Confirm)
            .note(format!(
                "{name} · {before} → {} · {}",
                choice.label(),
                version(candidate)
            ));
        if review.before.is_some() && wdeck_launcher::gamescope_x86() {
            page.push(
                Field::new("compatdata", "继续使用此游戏的兼容环境")
                    .note("切换版本可能改变兼容前缀，建议先在存档管理中核对进度")
                    .readonly(),
            );
        }
        if review.checking.is_some() {
            page.progress = "正在复核运行器".into();
        } else if !self.review_permitted(review) {
            page.error = "游戏正在使用或版本已变化，请返回重新检查".into();
        }
        page.push(Field::new("back", "取消").cancel());
        page.push(
            Field::new("adopt", "确认使用")
                .confirm(Emphasis::Primary)
                .off(review.checking.is_some() || !self.review_permitted(review)),
        );
        page
    }
    pub(super) fn review_action(&mut self, role: Role, review: &Review, key: &str) -> Result<()> {
        if key == "back" {
            self.cancel_runtime_review(review);
            return self.pop_back(role);
        }
        if review.intent.is_some() && self.known_task(&review.id) {
            if self.take_review_launch(review).is_some() {
                return self.open_task(&review.id);
            }
            return self.render_page(role);
        }
        let Some((choice, _)) = &review.selected else {
            if key == "rescan" {
                self.scan_runtimes();
                return self.render_page(role);
            }
            let Some(candidate) = self
                .control
                .runtime
                .installs
                .candidates
                .iter()
                .find(|candidate| choice_key(candidate.choice) == key)
            else {
                return Ok(());
            };
            let Ok(value) = &candidate.availability else {
                return self.render_page(role);
            };
            let mut confirm = review.clone();
            // An explicit new selection may change a pin after a switch.
            // It cannot inherit a cancelled Play.
            if let (Some(install), Some(intent)) = (review.install(), review.intent) {
                if !self.current_launch_step(install, intent, crate::library::intent::Step::Runtime)
                {
                    confirm.intent = None;
                }
            }
            confirm.selected = Some((candidate.choice, value.clone()));
            confirm.checked_root = self
                .control
                .runtime
                .steam
                .as_ref()
                .and_then(|state| state.ready())
                .cloned();
            if !self.review_permitted(&confirm) {
                self.inform("游戏正在使用或版本已变化，请重新检查");
                return self.render_page(role);
            }
            return self.push(role, View::Runtime(Box::new(confirm)));
        };
        if key != "adopt" || review.checking.is_some() || !self.review_permitted(review) {
            return self.render_page(role);
        }
        let ticket = self.pages.next();
        if !self.workers.queue(Work::RuntimeCheck(
            role,
            ticket,
            *choice,
            review.checked_root.clone(),
        )) {
            self.inform("检查队列繁忙，请稍后再试");
            return Ok(());
        }
        if let Some(View::Runtime(current)) = self.pages.view_mut(role) {
            current.checking = Some((ticket, self.focus.epoch));
        }
        self.render_page(role)
    }
    fn take_review_launch(
        &mut self,
        review: &Review,
    ) -> Option<crate::library::intent::LaunchIntent> {
        self.take_launch_step(
            review.install()?,
            review.intent?,
            crate::library::intent::Step::Runtime,
        )
    }

    pub(crate) fn adoption_checked(
        &mut self,
        role: Role,
        ticket: u64,
        read: Option<RuntimeFingerprint>,
    ) -> Result<()> {
        let Some((review, epoch)) = finish_check(self.pages.views_mut(role), ticket) else {
            return Ok(());
        };
        let current = role == GAME
            && self.focus.confirmed
            && self.accepts_page_reply(role, epoch)
            && self
                .management_install(role)
                .is_some_and(|install| Some(install) == review.install());
        let launch = if current {
            self.take_review_launch(&review)
        } else {
            self.cancel_runtime_review(&review);
            None
        };
        if launch.is_some() && self.known_task(&review.id) {
            return self.open_task(&review.id);
        }
        let approved = current
            && (review.intent.is_none() || launch.is_some())
            && review
                .selected
                .as_ref()
                .is_some_and(|(_, candidate)| read.as_ref() == Some(candidate))
            && self.review_permitted(&review)
            && self.admit_task();
        if !approved {
            if self
                .pages
                .stacks
                .get(&role)
                .is_some_and(|stack| stack.len() > 1)
            {
                self.pop(role)?;
            } else {
                self.render_page(role)?;
            }
            if wdeck_launcher::gamescope_x86() {
                self.workers.queue(Work::Scan);
            }
            self.inform("运行器未更改，请重新检查后选择");
            return Ok(());
        }
        let mut game = self.game(&review.id)?;
        game.options.runtime = read;
        self.save_game(&game)?;
        // Finish both review pages without initiating a return transition
        // between confirmation and the next explicitly planned window.
        let stack = self.pages.stacks.entry(role).or_default();
        stack.pop();
        if matches!(stack.last(), Some(View::Runtime(chooser))
            if chooser.selected.is_none() && chooser.id == review.id)
        {
            stack.pop();
        }
        let root = stack.is_empty();
        if root {
            stack.push(View::Game(review.id.clone()));
        }
        self.render_page(role)?;
        if let Some(launch) = launch {
            self.finish_launch_runtime(launch, &game)?;
        } else {
            self.inform("已为这款游戏确认运行器");
            if root {
                self.return_from_management(role)?;
            }
        }
        Ok(())
    }
    pub(crate) fn refresh_update_catalog(&mut self) -> Result<()> {
        if matches!(
            self.pages.view(UPDATES),
            Some(
                View::Runtimes(_)
                    | View::Updates(
                        updater::Screen::Advanced | updater::Screen::Banana(Some(_), _)
                    )
            )
        ) {
            self.render_page(UPDATES)?;
        }
        Ok(())
    }

    pub(crate) fn refresh_updates(&mut self) -> Result<()> {
        for role in [Role::Home, Role::Shell, Role::App(ManagementKind::Game)] {
            let refresh = match self.pages.view(role) {
                Some(View::Runtime(_)) => true,
                Some(View::Game(id)) => self.games.iter().any(|game| game.id() == id),
                _ => false,
            };
            if refresh {
                self.render_page(role)?;
            }
        }
        if self.pages.view(UPDATES) == Some(View::Diagnostics) {
            self.render_page(UPDATES)?;
        }
        self.refresh_update_catalog()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn runtime(build: &str) -> RuntimeFingerprint {
        RuntimeFingerprint {
            proton_build: build.into(),
            runtime_build: "4".into(),
            digest: format!("identity-{build}"),
        }
    }
    fn diagnostic(pairs: &[(RuntimeChoice, RuntimeFingerprint)]) -> RuntimeDiagnostic {
        RuntimeDiagnostic {
            recommended: pairs.first().map(|(choice, _)| *choice),
            candidates: pairs
                .iter()
                .map(|(choice, fingerprint)| wdeck_launcher::RuntimeCandidate {
                    choice: *choice,
                    availability: Ok(fingerprint.clone()),
                })
                .collect(),
        }
    }

    #[test]
    fn available_older_pin_is_not_listed_as_an_update() {
        let newer = RuntimeChoice::GamescopeProton11;
        let previous = RuntimeChoice::GamescopeProton10;
        let current = diagnostic(&[(newer, runtime("B")), (previous, runtime("A"))]);
        assert_eq!(
            affected(&[game(Some("A")), game(Some("B")), game(None)], &current).count(),
            0
        );
    }

    fn game(build: Option<&str>) -> db::Record {
        db::Record {
            install: wdeck_workflow::Installation {
                native_id: None,
                id: uuid::Uuid::new_v4(),
                name: "local".into(),
                developer: String::new(),
                root: "/test".into(),
                entry: "/test/file.exe".into(),
                origin: None,
                runner: Runner::Proton,
                art: Default::default(),
                vndb_work: None,
                vndb_release: None,
                category: "OTHER".into(),
                details: Default::default(),
                managed: None,
                position_version: 0,
            },
            options: db::Options {
                runtime: build.map(runtime),
                ..Default::default()
            },
            steam: None,
            title_override: false,
            art_overrides: 0,
            hidden: false,
            favorite: false,
            last_played: 0,
            added: 0,
            available: true,
        }
    }
    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn ally_update_center_routes_only_a_current_installation_to_game() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        let home = tempfile::tempdir()?;
        let paths = fixture_paths(home.path())?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(paths, false, tx, updates)?;
        let record = game(Some("A"));
        let key = format!("runtime:{}", record.id());
        let game_host = Role::App(ManagementKind::Game);
        core.games = vec![record.clone()];
        core.control.runtime.installs =
            diagnostic(&[(RuntimeChoice::ArmadaProton11, runtime("B"))]);
        core.open(Role::Home, Route::Updates)?;
        super::super::update_tests::present_updates(&mut core)?;
        core.push(UPDATES, View::Runtimes(0))?;
        let stale = core.pages.permits[&UPDATES].wire.revision;
        core.games.clear();
        core.field(UPDATES, stale, &key, String::new())?;
        assert!(core
            .management_cards()
            .all(|c| core.management.role(&c.id) != Some(game_host)));
        core.games.push(record.clone());
        core.refresh_updates()?;
        let revision = core.pages.permits[&UPDATES].wire.revision;
        assert_ne!(revision, stale);
        core.field(UPDATES, revision, &key, String::new())?;
        let game = core
            .management_cards()
            .find(|card| core.management.role(&card.id) == Some(game_host))
            .context("no Game instance")?;
        assert_eq!(present_actor(&mut core, game_host)?, game.id);
        assert!(matches!(
            core.pages.view(game_host),
            Some(View::Runtime(review)) if review.id == record.id()
        ));
        assert!(core.pages.permits[&game_host]
            .wire
            .id
            .starts_with("runtime."));
        assert_eq!(core.pages.view(UPDATES), Some(View::Runtimes(0)));
        assert!(core.pending_launch.is_empty());
        Ok(())
    }

    #[test]
    fn launch_requires_the_planned_window_step_and_original_installation() {
        use crate::focus::Target;
        use crate::library::intent::{LaunchIntent, Step};

        let original = game(None);
        let home = Target::ui(Role::Home, 1, "home".into());
        let game_window = Target::ui(GAME, 2, "app:game-a".into());
        let other = Target::ui(GAME, 2, "app:game-b".into());
        let mut launch = LaunchIntent::new(&original, home);
        let token = launch.id;
        launch.plan(Step::Runtime);
        assert!(!launch.activate(&game_window, 4));
        assert!(launch.register(GAME, &game_window.task));
        assert!(launch.awaiting(GAME, &game_window.task));
        assert!(!launch.awaiting(GAME, &other.task));
        assert!(!launch.awaiting(Role::Home, &game_window.task));
        assert!(launch.depends_on_task("home"));
        assert!(!launch.depends_on_task(&other.task));
        assert!(!launch.activate(&other, 4));
        assert!(launch.activate(&game_window, 4));
        assert!(!launch.awaiting(GAME, &game_window.task));
        assert!(launch.accepts(token, Step::Runtime, &game_window, 4));
        assert!(!launch.accepts(token, Step::Layout, &game_window, 4));
        assert!(!launch.accepts(uuid::Uuid::new_v4(), Step::Runtime, &game_window, 4));
        assert!(!launch.accepts(token, Step::Runtime, &game_window, 5));
        assert!(!launch.accepts(token, Step::Runtime, &other, 4));

        let mut changed = original.clone();
        changed.install.position_version += 1;
        assert!(!launch.applies(&changed));
        changed = original.clone();
        changed.options.args = "--other".into();
        assert!(!launch.applies(&changed));
        changed = original.clone();
        changed.hidden = true;
        assert!(!launch.applies(&changed));
        assert!(!launch.applies(&game(None)));
        assert!(launch.applies(&original));
        launch.plan(Step::Layout);
        assert!(launch.depends_on_task(&game_window.task));
        assert!(launch.depends_on_role(GAME));
        assert!(!launch.accepts(token, Step::Runtime, &game_window, 4));
        assert!(!launch.register(GAME, &game_window.task));
        assert!(!launch.activate(&game_window, 6));
        let layouts = Target::ui(Role::App(ManagementKind::Layouts), 3, "app:layouts".into());
        assert!(launch.register(layouts.role.unwrap(), &layouts.task));
        assert!(!launch.register(layouts.role.unwrap(), &layouts.task));
        assert!(launch.activate(&layouts, 6));
        assert!(launch.accepts(token, Step::Layout, &layouts, 6));
        assert!(!launch.activate(&layouts, 7));
        launch.plan(Step::Home);
        assert!(!launch.accepts(token, Step::Layout, &layouts, 6));
        assert!(!launch.activate(&Target::ui(Role::Home, 1, "home".into()), 8));
        assert!(launch.register(Role::Home, "home"));
        assert!(launch.activate(&Target::ui(Role::Home, 1, "home".into()), 8));
    }

    #[test]
    fn a_covered_check_never_applies_or_leaves_a_dead_ticket() {
        let review = Review {
            id: "g".into(),
            before: Some(runtime("A")),
            position: 0,
            selected: Some((RuntimeChoice::GamescopeProton11, runtime("B"))),
            checked_root: None,
            checking: Some((9, 12)),
            intent: None,
        };
        let mut stack = vec![
            View::Runtime(Box::new(review.clone())),
            View::Activity("g".into()),
        ];
        let mut restored = review.clone();
        restored.retire_stale_check(12);
        assert_eq!(restored.checking, Some((9, 12)));
        restored.retire_stale_check(13);
        assert!(restored.checking.is_none());
        assert!(finish_check(&mut stack, 8).is_none());
        assert_eq!(stack[0], View::Runtime(Box::new(review.clone())));
        assert!(finish_check(&mut stack, 9).is_none());
        stack.pop();
        assert!(finish_check(&mut stack, 9).is_none());
        assert!(matches!(&stack[0],View::Runtime(r) if r.checking.is_none()));
        stack[0] = View::Runtime(Box::new(review.clone()));
        stack.push(View::Activity("g".into()));
        if let View::Runtime(r) = &mut stack[0] {
            r.covered();
        }
        stack.pop();
        assert!(finish_check(&mut stack, 9).is_none());
        stack[0] = View::Runtime(Box::new(review));
        assert_eq!(
            finish_check(&mut stack, 9).map(|(_, epoch)| epoch),
            Some(12)
        );
        assert!(finish_check(&mut stack, 9).is_none());
    }

    #[test]
    fn launching_before_scan_cannot_silently_accept_a_future_upgrade() {
        use crate::library::pin_for_launch;
        let mut g = game(None);
        assert_eq!(pin_for_launch(&mut g, None), None);
        assert!(g.options.runtime.is_none());
        assert_eq!(pin_for_launch(&mut g, Some(&runtime("A"))), Some(true));
        assert_eq!(pin_for_launch(&mut g, Some(&runtime("B"))), Some(false));
        assert_eq!(pin_for_launch(&mut g, None), Some(false));
        assert_eq!(g.options.runtime, Some(runtime("A")));
        assert_eq!(
            affected(
                &[g],
                &diagnostic(&[(RuntimeChoice::GamescopeProton11, runtime("B"))])
            )
            .count(),
            1
        );
    }

    #[test]
    fn only_existing_proton_pins_appear_and_the_exact_digest_must_still_match() {
        let mut native = game(Some("A"));
        native.install.runner = Runner::Native;
        let mut steam = game(Some("A"));
        steam.steam = Some("1".into());
        let list = [native, steam, game(None), game(Some("A")), game(Some("B"))];
        let now = runtime("B");
        let choice = RuntimeChoice::GamescopeProton11;
        let live = diagnostic(&[(choice, now.clone())]);
        assert_eq!(affected(&list, &live).count(), 1);
        assert_eq!(affected(&list, &RuntimeDiagnostic::default()).count(), 2);
        let g = &list[3];
        let review = Review {
            id: g.id(),
            before: g.options.runtime.clone(),
            position: g.install.position_version,
            selected: Some((choice, now.clone())),
            checked_root: None,
            checking: None,
            intent: Some(uuid::Uuid::new_v4()),
        };
        assert!(review.matches(g, &live));
        let mut changed = now.clone();
        changed.digest.push('X');
        assert!(!review.matches(g, &diagnostic(&[(choice, changed)])));
        assert!(!review.matches(
            g,
            &diagnostic(&[(RuntimeChoice::GamescopeProton10, now.clone())])
        ));
        let mut altered = g.clone();
        altered.options.runtime = Some(now);
        assert!(!review.matches(&altered, &live));
        assert!(!review.matches(&list[4], &live));
    }

    #[test]
    #[ignore = "requires an isolated Xvfb session and disposable HOME"]
    fn native_runtime_actor_confirms_one_choice_and_preserves_it_on_retry() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        ensure!(crate::enabled("WD_ISOLATED") && crate::enabled("WD_RUNTIME_FIXTURE"));
        ensure!(wdeck_launcher::gamescope_x86());
        let home = PathBuf::from(std::env::var_os("HOME").context("fixture HOME")?);
        let data = home.join("runtime-test-data");
        let steam = home.join(".local/share/Steam");
        fs::create_dir_all(steam.join("steamapps"))?;
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            format!(r#""libraryfolders" {{ "0" "{}" }}"#, steam.display(),),
        )?;
        let executable = |path: &std::path::Path, data: &[u8]| -> Result<()> {
            fs::create_dir_all(path.parent().context("fixture parent")?)?;
            fs::write(path, data)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            Ok(())
        };
        let mut elf = [0; 64];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[18] = 62;
        for (proton, id, runtime, runtime_id) in [
            ("Proton 10.0", 3658110, "SteamLinuxRuntime_sniper", 1628350),
            ("Proton 11.0", 4628710, "SteamLinuxRuntime_4", 4183110),
        ] {
            let common = steam.join("steamapps/common");
            let proton_path = common.join(proton);
            let runtime_path = common.join(runtime);
            for (tool, appid) in [(proton, id), (runtime, runtime_id)] {
                fs::write(
                    steam.join(format!("steamapps/appmanifest_{appid}.acf")),
                    format!(
                        r#""AppState" {{ "appid" "{appid}" "installdir" "{tool}" "StateFlags" "4" "buildid" "{appid}" }}"#,
                    ),
                )?;
            }
            executable(&proton_path.join("proton"), b"#!/bin/sh\nexit 0\n")?;
            executable(&proton_path.join("files/bin/wineserver"), &elf)?;
            executable(
                &runtime_path.join("_v2-entry-point"),
                b"#!/bin/sh\nexit 0\n",
            )?;
            executable(
                &runtime_path.join("pressure-vessel/bin/pressure-vessel-wrap"),
                &elf,
            )?;
            fs::write(proton_path.join("version"), proton)?;
            fs::write(runtime_path.join("VERSIONS.txt"), runtime)?;
            fs::write(
                proton_path.join("toolmanifest.vdf"),
                format!(
                    r#""manifest" {{ "version" "2" "commandline" "/proton %verb%" "require_tool_appid" "{runtime_id}" }}"#,
                ),
            )?;
        }
        let cli = PathBuf::from(std::env::var("WD_STORAGE_BIN")?).join("wdeck-session");
        let output = std::process::Command::new(cli)
            .arg("--check-runtime")
            .output()?;
        let info = std::str::from_utf8(&output.stdout)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(info.contains("Proton 10.0") && info.contains("Proton 11.0"));
        assert!(info
            .lines()
            .any(|line| line.contains("Proton 11.0") && line.contains("建议使用")));
        assert!(!info.contains(home.to_str().unwrap()));

        let paths = crate::db::Paths {
            prefixes: data.join("prefixes"),
            saves: data.join("saves"),
            art: data.join("art"),
            bin: std::env::var("WD_STORAGE_BIN")?.into(),
            runtime: data.join("runtime"),
            platform: data.join("platform"),
            home,
            data,
        };
        for path in [&paths.prefixes, &paths.saves, &paths.art, &paths.runtime] {
            fs::create_dir_all(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(paths, false, tx, updates)?;
        let (sender, launches) = crossbeam_channel::unbounded();
        core.run.requests = sender;
        let root = core.paths.home.join("Example Game");
        fs::create_dir_all(&root)?;
        let mut record = game(None);
        record.install.root = root.clone();
        record.install.entry = "entry.exe".into();
        fs::write(root.join(&record.install.entry), b"synthetic entry")?;
        record.install.origin = Some(wdeck_storage::RootIdentity::capture(&root)?);
        core.save_game(&record)?;
        let id = record.id();
        let expires = Instant::now() + Duration::from_secs(20);
        while core.control.runtime.installs.candidates.len() != 2 {
            ensure!(Instant::now() < expires, "runtime discovery did not finish");
            let update = core.workers.rx.recv_timeout(Duration::from_secs(4))?;
            core.work(update)?;
        }
        core.focus.current = Some(crate::focus::Scene {
            base: crate::focus::Target::ui(Role::Home, 1, "home".into()),
            layer: None,
        });
        core.focus.confirmed = true;
        let press = |core: &mut Core, field: &str| -> Result<()> {
            let page = &core.pages.permits[&GAME].wire;
            assert!(
                page.accepts(page.revision, field, ""),
                "missing {field} on {}",
                page.id
            );
            core.field(GAME, page.revision, field, String::new())
        };
        let finish = |core: &mut Core| -> Result<()> {
            loop {
                let update = core.workers.rx.recv_timeout(Duration::from_secs(4))?;
                let checked = matches!(update, crate::workers::Update::RuntimeChecked(..));
                core.work(update)?;
                if checked {
                    return Ok(());
                }
            }
        };
        core.game_action(&id, GameAction::Play)?;
        let first_intent = core
            .monitor
            .launch_intent
            .as_ref()
            .context("planned Play")?
            .id;
        core.game_action(&id, GameAction::Play)?;
        assert_eq!(
            core.monitor.launch_intent.as_ref().map(|launch| launch.id),
            Some(first_intent)
        );
        core.finish_launch_layout(record.install.id, first_intent, true)?;
        assert_eq!(
            core.monitor.launch_intent.as_ref().map(|launch| launch.id),
            Some(first_intent)
        );
        let (role, task, _, _) = core.waiting.take().context("pending Game window")?;
        assert_eq!(role, GAME);
        assert!(!core.pages.permits.contains_key(&Role::Home));
        core.focus.current = Some(crate::focus::Scene {
            base: crate::focus::Target::ui(GAME, 2, task.clone()),
            layer: None,
        });
        core.focus.phase = crate::focus::Phase::Idle;
        core.focus.confirmed = true;
        core.present_management(GAME, &task)?;
        let committed = core.focus.current.clone().context("Game focus")?;
        core.activated(committed)?;
        assert!(core.monitor.launch_intent.is_some());
        assert_eq!(core.pages.permits[&GAME].wire.id, "runtime.choose");
        assert!(
            core.game(&id)?.options.runtime.is_none() && !core.pending_launch.contains_key(&id)
        );
        press(&mut core, "proton-10")?;
        press(&mut core, "adopt")?;
        core.focus.epoch += 1;
        finish(&mut core)?;
        assert!(core.game(&id)?.options.runtime.is_none());
        assert!(core.monitor.launch_intent.is_none());
        assert_eq!(core.pages.permits[&GAME].wire.id, "runtime.choose");
        core.finish_launch_layout(record.install.id, first_intent, true)?;
        assert!(!core.pending_launch.contains_key(&id));

        // A queued reply can beat the compositor handoff during session exit.
        press(&mut core, "proton-10")?;
        press(&mut core, "adopt")?;
        core.control.leaving = Some(GAME);
        finish(&mut core)?;
        assert!(core.game(&id)?.options.runtime.is_none());
        assert!(!core.pending_launch.contains_key(&id));
        core.control.leaving = None;
        assert_eq!(core.pages.permits[&GAME].wire.id, "runtime.choose");

        // Apply from the settings entry without dispatching a real game.
        core.push(GAME, View::Game(id.clone()))?;
        let revision = core.pages.permits[&GAME].wire.revision;
        assert!(core.game_editor_allowed(revision, "args"));
        assert!(!core.game_editor_allowed(revision, "profile"));
        assert!(!core.game_editor_allowed(revision.wrapping_add(1), "args"));
        core.start_review(GAME, &core.game(&id)?)?;
        assert!(!core.game_editor_allowed(revision, "args"));
        press(&mut core, "proton-10")?;
        press(&mut core, "adopt")?;
        finish(&mut core)?;
        let pin = core.game(&id)?.options.runtime.context("confirmed 10.0")?;
        assert_eq!(pin.proton_build, "3658110");
        assert!(core.control.runtime.installs.exact(&pin).is_some());
        assert_ne!(core.control.runtime.recommended(), Some(&pin));
        assert_eq!(
            affected(&core.games, &core.control.runtime.installs).count(),
            0
        );
        assert!(!core.pending_launch.contains_key(&id));

        // A fresh Play may adopt a runtime and hand the same intent to the
        // singleton layout chooser. Closing that cold destination revokes it.
        core.save_game(&record)?;
        core.focus.current = Some(crate::focus::Scene {
            base: crate::focus::Target::ui(Role::Home, 1, "home".into()),
            layer: None,
        });
        core.game_action(&id, GameAction::Play)?;
        let intent = core
            .monitor
            .launch_intent
            .as_ref()
            .context("second Play")?
            .id;
        let (role, destination, ..) = core.waiting.take().context("Game review")?;
        assert_eq!((role, &destination), (GAME, &task));
        let review = crate::focus::Scene {
            base: crate::focus::Target::ui(role, 2, destination.clone()),
            layer: None,
        };
        core.focus.current = Some(review.clone());
        core.focus.phase = crate::focus::Phase::Idle;
        core.focus.confirmed = true;
        core.present_management(role, &destination)?;
        core.activated(review)?;
        press(&mut core, "proton-10")?;
        press(&mut core, "adopt")?;
        finish(&mut core)?;
        let (role, layout, ..) = core.waiting.clone().context("layout after adoption")?;
        assert_eq!(role, LAYOUTS);
        assert_eq!(
            core.monitor.launch_intent.as_ref().map(|call| call.id),
            Some(intent)
        );
        assert_eq!(core.game(&id)?.options.runtime, Some(pin));
        core.close_internal(&layout)?;
        assert!(core.monitor.launch_intent.is_none());
        core.finish_launch_layout(record.install.id, intent, true)?;
        assert!(launches.is_empty());

        let new_library = core.paths.home.join("new-external-library");
        let destination = new_library.join("published-game");
        let known = crate::catalog::steam_protection_now()?;
        let original_root = wdeck_launcher::steam_root_state();
        assert!(
            crate::catalog::recheck_steam_scope(&known, [destination.as_path()].into_iter())
                .is_ok()
        );
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            format!(
                r#""libraryfolders" {{ "0" "{}" "1" "{}" }}"#,
                steam.display(),
                new_library.display(),
            ),
        )?;
        assert_eq!(wdeck_launcher::steam_root_state(), original_root);
        assert!(
            crate::catalog::recheck_steam_scope(&known, [destination.as_path()].into_iter())
                .is_err()
        );
        assert!(crate::catalog::recheck_steam_scope(&known, [root.as_path()].into_iter()).is_ok());
        Ok(())
    }
}
