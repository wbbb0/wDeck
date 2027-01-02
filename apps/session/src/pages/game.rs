use super::*;
use crate::db::{PauseMode, Record};
use crate::interaction::ProfileAccess;
use perf::{Filter, Profile, Scaler};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GameTab {
    Info,
    Run,
    Install,
}

enum MoveDestination {
    Choose,
    Import,
    Storage,
}

impl GameTab {
    const ALL: [Self; 3] = [Self::Info, Self::Run, Self::Install];
    const LABELS: [&'static str; 3] = ["游戏信息", "运行设置", "安装管理"];

    fn select(self, key: &str) -> Option<Self> {
        let target = tab_index(self as usize, Self::ALL.len(), key)?;
        Self::ALL.get(target).copied()
    }
}

pub(super) fn tab_index(current: usize, count: usize, key: &str) -> Option<usize> {
    let target = match key {
        "tab-prev" => (current + count - 1) % count,
        "tab-next" => (current + 1) % count,
        _ => key.strip_prefix("step-")?.parse::<usize>().ok()?,
    };
    (target < count && target != current).then_some(target)
}

fn describe_catalog(page: &mut Page, game: &wdeck_protocol::Game, released: &str) {
    if game.art.cover.is_empty() {
        page.art.clone_from(if game.art.logo.is_empty() {
            &game.art.icon
        } else {
            &game.art.logo
        });
    } else {
        page.art.clone_from(&game.art.cover);
        page.logo.clone_from(&game.art.logo);
    }
    page.note = if game.makers.is_empty() {
        game.developer.clone()
    } else {
        game.makers
            .iter()
            .map(|maker| maker.name.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    page.push(
        Field::new("category", "游戏类型")
            .value(wdeck_protocol::category_name(&game.category))
            .readonly(),
    );
    if !released.is_empty() {
        page.push(
            Field::new("released", "发行时间")
                .value(released)
                .readonly(),
        );
    }
    if !game.aliases.is_empty() {
        page.push(
            Field::new("aliases", "游戏别名")
                .note(game.aliases.join(" · "))
                .readonly(),
        );
    }
}

pub(super) fn select<T: Copy + Eq>(
    key: &str,
    title: &str,
    default: &str,
    items: &[T],
    now: Option<T>,
    label: impl Fn(T) -> String,
) -> Field {
    let index = now
        .and_then(|n| items.iter().position(|&v| v == n))
        .map_or(0, |i| i + 1);
    Field::new(key, title).choice(
        std::iter::once(default.into()).chain(items.iter().copied().map(label)),
        index,
    )
}
pub(super) fn selected<T: Copy>(items: &[T], s: &str) -> Result<Option<T>> {
    let n = s.parse::<usize>()?;
    if n == 0 {
        Ok(None)
    } else {
        Ok(Some(*items.get(n - 1).context("unsupported option")?))
    }
}

pub(super) fn profile_label(profile: Profile) -> &'static str {
    match profile {
        Profile::Eco => "节能",
        Profile::Balanced => "均衡",
        Profile::Performance => "性能",
    }
}

const PAUSE_MODES: &[PauseMode] = &[PauseMode::Auto, PauseMode::Manual];

fn game_pause_field(mode: Option<PauseMode>) -> Field {
    select(
        "game-pause",
        "自动冻结",
        "跟随设置",
        PAUSE_MODES,
        mode,
        |mode| match mode {
            PauseMode::Auto => "冻结".into(),
            PauseMode::Manual => "不冻结".into(),
        },
    )
    .note("联机游戏建议选「不冻结」")
}

const PERCENT: &[u8] = &[50, 60, 67, 75, 80, 90, 100];
const LOCALES: &[(&str, &str)] = &[
    ("跟随系统", ""),
    ("日本語", "ja_JP.UTF-8"),
    ("简体中文", "zh_CN.UTF-8"),
    ("繁體中文", "zh_TW.UTF-8"),
    ("English", "en_US.UTF-8"),
];

impl Core {
    pub(crate) fn open_game_view(&mut self, install: uuid::Uuid, view: View) -> Result<()> {
        if !matches!(view, View::Patch(..)) && self.patches.has_draft(install) {
            if matches!(view, View::Game(..)) {
                return self.open_game_patch(install);
            }
            self.inform("请先完成或退出此游戏的补丁向导");
            return Ok(());
        }
        if !self
            .games
            .iter()
            .any(|game| game.install.id == install && !game.hidden)
        {
            self.inform("游戏已不可用，请重新选择");
            return Ok(());
        }
        self.open_management(ManagementKind::Game, Some(install), Some(view))
    }

    // A page revision identifies the projected controls. The installation
    // belongs to the window, independently of the strings in those controls.
    pub(super) fn game_view_live(&self, role: Role, view: &View) -> bool {
        let install = match view {
            View::Patch(install, request) => {
                return role == GAME
                    && self.management_install(role) == Some(*install)
                    && self.patches.matches(*install, *request);
            }
            View::GameMenu(id) | View::Game(id, _) | View::MoveGame(id) | View::Remove(id) => {
                uuid::Uuid::parse_str(id).ok()
            }
            View::SteamInstall {
                id,
                app,
                position,
                root,
            } => {
                let Ok(install) = uuid::Uuid::parse_str(id) else {
                    return false;
                };
                return role == GAME
                    && self.management_install(role) == Some(install)
                    && self.monitor.catalog.steam_root.as_ref() == root.as_ref()
                    && self.games.iter().any(|record| {
                        record.install.id == install
                            && !record.hidden
                            && record.install.position_version == *position
                            && record.steam.as_ref() == Some(app)
                    });
            }
            View::Runtime(review) => review.install(),
            View::Repair(id) => self.repair_install(role, *id),
            _ => return true,
        };
        install.is_some_and(|install| {
            (role != GAME || self.management_install(role) == Some(install))
                && self
                    .games
                    .iter()
                    .any(|game| game.install.id == install && !game.hidden)
        })
    }

    pub(crate) fn game_editor_allowed(&self, revision: u64, key: &str) -> bool {
        let Some(permit) = self.pages.permits.get(&GAME) else {
            return false;
        };
        let password = key == "patch.password"
            && matches!(permit.view, View::Patch(..))
            && self.focus.page_receiver(self.focus.epoch, GAME) == Some(GAME);
        (password
            || (matches!(key, "args" | "cwd" | "java")
                && matches!(permit.view, View::Game(_, GameTab::Run))))
            && self.pages.view(GAME).as_ref() == Some(&permit.view)
            && self.game_view_live(GAME, &permit.view)
            && permit.wire.revision == revision
            && permit.wire.field(key).is_some_and(|field| {
                !field.disabled
                    && matches!(field.control, Control::Text { secret, .. } if secret == password)
            })
    }

    #[cfg(test)]
    pub(crate) fn game_permit_for_test(&self) -> &Page {
        &self.pages.permits[&GAME].wire
    }

    pub(crate) fn refresh_profile_choices(&mut self) -> Result<()> {
        // The shelf already uses its source revision for the focus epoch.
        if self.pages.view_ref(Role::Shell) == Some(&View::Shelf(ShelfTab::System)) {
            self.pages.permits.remove(&Role::Shell);
            self.render_page(Role::Shell)?;
        }
        self.refresh_performance_pages()
    }

    pub(super) fn profile_status(&self) -> &'static str {
        match self.control.profile_access {
            ProfileAccess::Pending if !self.managed => "未检测到",
            ProfileAccess::Pending if !perf::system_controls_supported() => "不支持",
            ProfileAccess::Pending => "检测中",
            ProfileAccess::Unsupported => "不支持",
            ProfileAccess::Unavailable => "暂不可用",
            ProfileAccess::Active | ProfileAccess::External => "可用",
        }
    }

    fn unavailable_profile(&self) -> Field {
        Field::new("profile", "性能预设")
            .value(self.profile_status())
            .readonly()
    }

    pub(super) fn profile_field(&self, preference: Option<Profile>) -> Field {
        let caps = &self.control.capabilities;
        let profile = caps.effective_profile(preference, None);
        let index = caps
            .profiles
            .iter()
            .position(|&value| Some(value) == profile);
        Field::new("profile", "性能预设").choice(
            caps.profiles.iter().copied().map(profile_label),
            index.unwrap_or_default(),
        )
    }

    pub(super) fn profile_override_field(&self, game_profile: Option<Profile>) -> Field {
        let caps = &self.control.capabilities;
        let Some(profile) = caps.effective_profile(game_profile, None) else {
            return self.unavailable_profile();
        };
        let mut field = select(
            "profile",
            "性能预设",
            &format!("跟随应用设置（{}）", profile_label(profile)),
            &caps.profiles,
            self.control.profile_override,
            |value| profile_label(value).into(),
        );
        if self.control.profile_access == ProfileAccess::External {
            field = field.note("自动应用已暂停，重新选择后生效");
        }
        field
    }

    pub(super) fn set_profile_override(&mut self, value: &str) -> Result<()> {
        if !self.control.capabilities.profiles.is_empty() {
            self.control.profile_override = selected(&self.control.capabilities.profiles, value)?;
            self.control.profile_access = ProfileAccess::Active;
            self.update_performance()?;
        }
        Ok(())
    }

    pub(super) fn fps_field(&self, fps: Option<u32>) -> Field {
        select(
            "fps",
            "帧率上限",
            "不限制",
            &self.control.capabilities.frame_limits,
            fps,
            |x| format!("{x} FPS"),
        )
    }
    pub(crate) fn open_game_management(&mut self, record: &Record) -> Result<()> {
        let tab = if !record.available
            || (record.steam.is_some() && !self.monitor.catalog.ready(record))
        {
            GameTab::Install
        } else {
            GameTab::Run
        };
        self.open_game_view(record.install.id, View::Game(record.id(), tab))
    }

    fn layout_field(&self, key: &str, id: &str, detail: bool) -> Field {
        let mut field = Field::new(key, "输入布局").jump().glyph("gamepad");
        if let Ok(summary) = self.layouts.summary(&self.db, Some(id)) {
            field.value = summary.name;
            if detail {
                field.detail = summary.detail;
            }
        }
        field
    }

    fn patch_field_for_game(&self, record: &Record, role: Role) -> Option<Field> {
        let id = record.install.id;
        if record.steam.is_none() || record.hidden {
            return None;
        }
        let resume = self.patches.has_draft(id)
            || self.patch_jobs.running(id).is_some()
            || self.patch_jobs.review(id).is_some();
        if !resume && !self.monitor.catalog.ready(record) {
            return None;
        }
        let mut field = Field::new(
            "patch",
            if resume {
                "继续安装补丁"
            } else {
                "安装补丁"
            },
        )
        .glyph("download");
        if !resume {
            if let Err(error) = self.check_patch_candidate(record) {
                field = field.unavailable_if(true, error.to_string());
            }
        }
        Some(if role == Role::Home {
            field.jump()
        } else {
            field.child()
        })
    }

    // Resolve only the selected install. Library publication never joins
    // layouts or projects a per-install menu for every game.
    pub(super) fn game_menu(&self, record: &Record) -> Page {
        let game = self.library_game(record);
        let prepare = game.primary_action() == GameAction::Runner(RunnerReadiness::Prepare);
        let mut menu = Page::new(format!("game.menu.{}", game.id), game.name).style(Style::Dialog);
        menu.push(
            Field::new(
                "favorite",
                if game.favorite {
                    "取消收藏"
                } else {
                    "加入收藏"
                },
            )
            .glyph(if game.favorite {
                "unfavorite"
            } else {
                "favorite"
            })
            .action(),
        );
        menu.push(Field::new("settings", "游戏管理").jump().glyph("settings"));
        menu.push(self.layout_field("profile", &game.id, false));
        if let Some(patch) = self.patch_field_for_game(record, Role::Home) {
            menu.push(patch);
        }
        if prepare {
            menu.push(Field::new("prepare", "提前准备").jump().glyph("download"));
        }
        if game.state.stoppable {
            menu.push(Field::new("stop", "停止游戏").action().danger());
        }
        let moving = self.transfers.blocks(record.install.id) || self.repairing(record.install.id);
        let importing = self.workflow.reserves_install(&record.install);
        let patching = self.patch_reserves(record);
        for field in &mut menu.fields {
            field.disabled |= field.key != "settings"
                && (moving
                    || (field.key != "favorite"
                        && (importing || (patching && field.key != "patch"))));
        }
        menu
    }

    pub(crate) fn menu_running(&self) -> Option<bool> {
        let (id, _) = self.open_game_menu()?;
        Some(self.monitor.home_runs.contains_key(id))
    }

    // Compare the actual offer, not just the previous broadcast: Home can
    // open a menu between process notifications. Pausing alone changes no row.
    pub(crate) fn sync_game_menu_run(&mut self, was_running: Option<bool>) {
        let Some(was_running) = was_running else {
            return;
        };
        let Some((id, page)) = self.open_game_menu() else {
            return;
        };
        let run = self.monitor.home_runs.get(id);
        let stop_changed = page.field("stop").is_some() != run.is_some_and(|s| s.stoppable);
        if !stop_changed && was_running == run.is_some() {
            return;
        }
        let changed = stop_changed
            || self
                .menu_record(id)
                .is_some_and(|record| self.conditional_menu_changed(record, page));
        if changed && self.render_page(Role::Home).is_err() {
            self.inform("游戏状态已变化，请重新打开菜单");
        }
    }

    fn open_game_menu(&self) -> Option<(&str, &Page)> {
        let View::GameMenu(id) = self.pages.view_ref(Role::Home)? else {
            return None;
        };
        let permit = self.pages.permits.get(&Role::Home)?;
        permit.wire.field("favorite")?; // Exclude expired and power progress pages.
        Some((id, &permit.wire))
    }

    fn menu_record(&self, id: &str) -> Option<&Record> {
        let install = uuid::Uuid::parse_str(id).ok()?;
        self.games
            .iter()
            .find(|r| r.install.id == install && !r.hidden)
    }

    fn conditional_menu_changed(&self, record: &Record, page: &Page) -> bool {
        if record.steam.is_some() {
            return page.field("patch") != self.patch_field_for_game(record, Role::Home).as_ref();
        }
        record.install.runner.platform().is_some()
            && (page.field("prepare").is_some()
                != (self.library_game(record).primary_action()
                    == GameAction::Runner(RunnerReadiness::Prepare)))
    }

    pub(crate) fn refresh_steam_menu(&mut self) -> Result<()> {
        let Some((id, page)) = self.open_game_menu() else {
            return Ok(());
        };
        if self.menu_record(id).is_some_and(|record| {
            record.steam.is_some() && self.conditional_menu_changed(record, page)
        }) {
            self.render_page(Role::Home)?;
        }
        Ok(())
    }

    pub(super) fn game_menu_field(&mut self, id: &str, key: &str) -> Result<()> {
        let action = match key {
            "favorite" => GameAction::Favorite,
            "settings" => GameAction::Settings,
            "profile" => GameAction::Profile,
            "patch" => GameAction::Patch,
            "prepare" => GameAction::Prepare,
            "stop" => GameAction::Stop,
            _ => return Ok(()),
        };
        // A running game may have exited while the sheet was open. Never
        // let a stale Stop fall through to a different background action.
        let live = self.game_menu(&self.game(id)?);
        if live.field(key).is_none_or(|f| !f.checked("")) {
            return self.render_page(Role::Home);
        }
        self.pop(Role::Home)?;
        self.game_action(id, action)
    }

    pub(super) fn game_page(&mut self, r: &Record, tab: GameTab) -> Page {
        let mut page = Page::new(format!("game.{}", r.id()), &r.install.name);
        match tab {
            GameTab::Info => self.game_info(&mut page, r),
            GameTab::Run => self.run_settings(&mut page, r),
            GameTab::Install => self.installation_fields(&mut page, r),
        }
        let moving = self.transfers.blocks(r.install.id);
        let repairing = self.repairing(r.install.id);
        let importing = self.workflow.reserves_install(&r.install);
        let patching = self.patch_reserves(r);
        if self.disk.blocks(r.install.id) || moving || repairing || importing || patching {
            for field in &mut page.fields {
                if matches!(field.control, Control::Read | Control::Path)
                    || (field.key == "library-transfer"
                        && (moving || self.workflow.relocating(&r.install.id)))
                    || (repairing
                        && matches!(field.key.as_str(), "repair-entry" | "repair-relocate"))
                    || (patching && field.key == "patch")
                {
                    continue;
                }
                field.disabled = true;
            }
        }
        page.tab_bar(&GameTab::LABELS, tab as usize);
        page
    }

    fn run_settings(&self, p: &mut Page, r: &Record) {
        // Even identical choices need a fresh permit after an owner change.
        // Keep the previous page available to compare unrelated text edits.
        p.revision = self.control.profile_generation.unwrap_or_default();
        let options = &r.options;
        let game = &r.install;
        let key = r.id();
        p.push(self.layout_field("layout", &key, true));
        p.push(
            Field::new("blur-task-preview", "模糊后台预览")
                .toggle(options.blur_task_preview)
                .note("只模糊多任务中的卡片画面。"),
        );
        p.push(game_pause_field(options.pause));
        if !self.control.capabilities.profiles.is_empty() {
            p.push(self.profile_field(options.performance.profile));
        } else if self.control.profile_access == ProfileAccess::Unavailable {
            p.push(self.unavailable_profile());
        }
        if !self.control.capabilities.frame_limits.is_empty() {
            p.push(self.fps_field(options.performance.frame_limit));
        }
        if game.runner == Runner::Steam {
            return;
        }
        let deferred = p.fields.len();
        let n = &self.control.nested;
        if n.render_size {
            p.push(select(
                "size",
                "渲染比例",
                "原生",
                PERCENT,
                options.graphics.render_percent,
                |v| format!("{v}%"),
            ));
        }
        if !n.scalers.is_empty() {
            p.push(select(
                "scaler",
                "缩放模式",
                "默认",
                &n.scalers,
                options.graphics.scaler,
                |v| {
                    match v {
                        Scaler::Auto => "自动",
                        Scaler::Integer => "整数倍",
                        Scaler::Fit => "适应屏幕",
                        Scaler::Fill => "填充屏幕",
                        Scaler::Stretch => "拉伸",
                    }
                    .into()
                },
            ));
        }
        if !n.filters.is_empty() {
            p.push(select(
                "filter",
                "缩放滤镜",
                "默认",
                &n.filters,
                options.graphics.filter,
                |v| {
                    match v {
                        Filter::Linear => "线性",
                        Filter::Nearest => "最近邻",
                        Filter::Fsr => "FSR",
                        Filter::Nis => "NIS",
                        Filter::Pixel => "像素",
                        Filter::Sgsr => "SGSR",
                    }
                    .into()
                },
            ));
        }
        if options.graphics != Default::default() {
            p.push(Field::new("reset", "恢复原生画面").action());
        }
        if game.runner.platform().is_none() {
            p.push(
                Field::new("locale", "运行语言").choice(
                    LOCALES.iter().map(|x| x.0),
                    LOCALES
                        .iter()
                        .position(|x| x.1 == options.locale)
                        .unwrap_or(0),
                ),
            );
            p.push(
                Field::new("args", "启动参数")
                    .edit(2048)
                    .keep_edit()
                    .value(&options.args),
            );
            p.push(
                Field::new("cwd", "工作目录")
                    .note("相对游戏目录，留空使用程序所在目录")
                    .edit(512)
                    .keep_edit()
                    .value(&options.working_dir),
            );
        }
        if game.runner == Runner::Java {
            p.push(
                Field::new("java", "Java 路径")
                    .note("留空使用系统 Java")
                    .edit(512)
                    .keep_edit()
                    .value(&options.java),
            );
        }
        if game.runner == Runner::Proton {
            let runtime = &self.control.runtime;
            let recommended = runtime.recommended();
            let pin = options.runtime.as_ref();
            // A fresh review may reopen the very same tab. Replaying a
            // parked instance must never reset its last focused control.
            if self.management.entering_game(&key)
                && pin.is_some_and(|fingerprint| runtime.installs.exact(fingerprint).is_none())
            {
                p.cursor = "runtime".into();
                p.cursor_request = self.focus.epoch;
            }
            if wdeck_launcher::gamescope_x86() {
                let active = pin.and_then(|fingerprint| runtime.installs.exact(fingerprint));
                let status = active
                    .map(|candidate| candidate.choice.label())
                    .unwrap_or_else(|| {
                        if pin.is_some() {
                            "已确认的运行器暂不可用"
                        } else {
                            ""
                        }
                    });
                let mut row = Field::new("runtime", "选择 Proton 运行器")
                    .child()
                    .value(status);
                if let Some(fingerprint) = pin {
                    row = row.note(format!(
                        "Proton 构建 {} · Runtime 构建 {}",
                        fingerprint.proton_build, fingerprint.runtime_build
                    ));
                }
                p.push(row);
            } else {
                let outdated = pin.is_some_and(|fingerprint| Some(fingerprint) != recommended);
                p.push(
                    Field::new(
                        "runtime",
                        if outdated {
                            "确认使用已更新的 Proton"
                        } else {
                            "Proton ARM64"
                        },
                    )
                    .value(recommended.map_or("未找到", |v| v.proton_build.as_str()))
                    .unavailable_if(recommended.is_none(), "请在 Steam 检查运行器")
                    .unavailable_if(
                        recommended.is_some() && recommended == pin,
                        "已使用当前版本",
                    ),
                );
            }
        }
        if self.tasks.present(&key) {
            for f in &mut p.fields[deferred..] {
                f.effect = EffectTime::NextLaunch;
            }
        }
    }

    fn game_info(&mut self, p: &mut Page, g: &Record) {
        let i = &g.install;
        p.style = Style::Detail;
        let game = g.game(false);
        describe_catalog(p, &game, &i.details.released);
        p.push(self.monitor.playtime.field(&self.db, i.id));
        p.push(Field::new("metadata", "编辑游戏资料").jump().glyph("edit"));
        if g.steam.is_none() {
            p.push(
                Field::new("saves", "存档管理")
                    .jump()
                    .glyph("folder")
                    .note(self.sync_description(g.install.id)),
            );
        }
    }

    fn move_destination(&self, game: &Record) -> MoveDestination {
        if self.workflow.relocating(&game.install.id) {
            MoveDestination::Import
        } else if self.transfers.blocks(game.install.id)
            || !self.workflow.outside_library(&game.install)
        {
            MoveDestination::Storage
        } else {
            MoveDestination::Choose
        }
    }

    fn installation_fields(&self, p: &mut Page, g: &Record) {
        let i = &g.install;
        let game = g.game(false);
        p.push(
            Field::new("origin", "运行方式")
                .value(game.origin())
                .readonly(),
        );
        if let Runner::Emulated(platform) = i.runner {
            let state = self
                .runner_readiness(g)
                .unwrap_or(RunnerReadiness::Unavailable);
            let status = match state {
                RunnerReadiness::Prepare => "尚未准备游戏",
                RunnerReadiness::Ready => "已准备好",
                RunnerReadiness::Unavailable => "当前设备或运行环境不可用",
                RunnerReadiness::Unsupported => "当前构建暂无匹配的游戏宿主",
                RunnerReadiness::Install => "尚未安装",
                RunnerReadiness::Busy => "查看运行器任务",
            };
            p.push(
                Field::new("runner", "运行器")
                    .jump()
                    .value(platform.runner_name())
                    .note(status)
                    .off(g.hidden),
            );
            if let Some(id) = i.native_id {
                p.push(
                    Field::new("native-id", "平台游戏 ID")
                        .value(format!("{id:016X}"))
                        .readonly(),
                );
            }
        }
        if let Some(s) = &g.steam {
            p.push(Field::new("appid", "Steam AppID").value(s).readonly());
            let state = self.monitor.catalog.state(g);
            p.push(
                Field::new("steam-state", "安装状态")
                    .value(state.label())
                    .readonly(),
            );
            if state == catalog::State::Absent {
                p.push(
                    Field::new("install", "在 Steam 中安装")
                        .glyph("steam")
                        .off(!self.can_install(g)),
                );
            }
            p.push(Field::new("steam", "打开 Steam").glyph("steam"));
            if let Some(patch) = self.patch_field_for_game(g, GAME) {
                p.push(patch);
            }
        }
        p.push(
            Field::new("folder", "游戏目录")
                .jump()
                .note(i.root.to_string_lossy().as_ref())
                .glyph("folder")
                .off(!g.available || (g.steam.is_some() && !self.monitor.catalog.ready(g))),
        );
        if !i.entry.as_os_str().is_empty() {
            p.push(
                Field::new("entry", "启动程序")
                    .note(i.entry.to_string_lossy().as_ref())
                    .readonly(),
            );
        }
        if g.steam.is_none() && !g.hidden {
            p.push(Field::new("repair-entry", "更换启动程序").child());
            p.push(Field::new("repair-relocate", "重新定位游戏目录").child());
            let destination = self.move_destination(g);
            let label =
                if matches!(destination, MoveDestination::Import) || self.transfers.blocks(i.id) {
                    "继续移动游戏"
                } else {
                    "移动游戏"
                };
            let field = Field::new("library-transfer", label);
            p.push(match destination {
                MoveDestination::Choose => field.menu(),
                MoveDestination::Import | MoveDestination::Storage => field.jump(),
            });
        }
        if i.runner == Runner::Proton {
            p.push(
                Field::new("prefix", "独立前缀")
                    .jump()
                    .note(self.paths.prefixes.join(g.id()).to_string_lossy().as_ref())
                    .glyph("folder"),
            );
        }
        p.push(
            Field::new("hide", "隐藏游戏")
                .glyph("hidden")
                .action()
                .danger()
                .off(self.tasks.present(&g.id()) || self.pending_launch.contains_key(&g.id())),
        );
    }

    pub(super) fn move_game_page(&self, game: &Record) -> Page {
        Page::new(format!("move.{}", game.id()), "移动游戏")
            .style(Style::Dialog)
            .fields([
                Field::new("move-default", "默认游戏库")
                    .jump()
                    .note(self.workflow.root().to_string_lossy())
                    .glyph("folder"),
                Field::new("move-other", "选择其他卷上的游戏库")
                    .jump()
                    .glyph("storage"),
            ])
    }

    pub(super) fn steam_install_page(&self, game: &Record) -> Page {
        Page::new(format!("install.{}", game.id()), "用 Steam 安装游戏？")
            .style(Style::Confirm)
            .note(format!("{} · 将打开 Steam 安装向导", game.install.name))
            .fields([
                Field::new("back", "取消").cancel(),
                Field::new("steam.install", "打开安装向导")
                    .confirm(Emphasis::Primary)
                    .off(!self.can_install(game)),
            ])
    }

    pub(super) fn remove_page(&self, g: &Record) -> Page {
        Page::new(format!("hide.{}", g.id()), "从游戏库隐藏？")
            .note(format!(
                "{} · 保留游戏、布局和存档，可在“已隐藏的游戏”中恢复",
                g.install.name
            ))
            .style(Style::Confirm)
            .fields([
                Field::new("back", "取消").cancel(),
                Field::new("remove", "隐藏游戏").confirm(Emphasis::Warning),
            ])
    }
    pub(super) fn game_field(
        &mut self,
        role: Role,
        id: &str,
        key: &str,
        value: String,
    ) -> Result<()> {
        let mut g = self.game(id)?;
        if let Some(View::Game(_, tab)) = self.pages.view(role) {
            if let Some(next) = tab.select(key) {
                return self.push(role, View::Game(id.into(), next));
            }
        }
        if key == "patch" {
            if self
                .patch_field_for_game(&g, role)
                .is_none_or(|field| !field.checked(""))
            {
                return self.render_page(role);
            }
            return self.game_action(id, GameAction::Patch);
        }
        if matches!(
            key,
            "library-transfer"
                | "move-default"
                | "move-other"
                | "repair-entry"
                | "repair-relocate"
                | "hide"
                | "remove"
        ) && self.preparing_game(g.install.id)
        {
            self.inform("请先完成或取消游戏准备");
            return Ok(());
        }
        if g.install.runner.platform().is_some()
            && matches!(
                key,
                "args" | "cwd" | "locale" | "java" | "prefix" | "runtime"
            )
        {
            return Ok(());
        }
        if key != "back" && self.patch_reserves(&g) {
            self.inform("请等待游戏补丁安装完成");
            return Ok(());
        }
        if key == "library-transfer" {
            return match self.move_destination(&g) {
                MoveDestination::Import => self.game_action(id, GameAction::Relocate),
                MoveDestination::Storage => self.begin_transfer(g.install.id),
                MoveDestination::Choose => self.push(role, View::MoveGame(id.into())),
            };
        }
        if self.transfers.blocks(g.install.id) && key != "back" {
            self.inform("请先完成此游戏的跨盘迁移");
            return Ok(());
        }
        if self.disk.blocks(g.install.id) && key != "back" {
            self.inform("请先完成存储管理操作");
            return Ok(());
        }
        match key {
            "repair-entry" => return self.start_repair(role, g, repair::Kind::Entry),
            "repair-relocate" => return self.start_repair(role, g, repair::Kind::Relocate),
            _ => {}
        }
        if self.repairing(g.install.id) && key != "back" {
            self.inform("请先完成此游戏的修复");
            return Ok(());
        }
        if self.workflow.reserves_install(&g.install) && key != "back" {
            self.inform("请先在导入器中处理此游戏的文件操作");
            return Ok(());
        }
        let offer_install = key == "install" && self.can_install(&g);
        let settings = &mut g.options;
        let caps = &self.control.capabilities;
        let nested = &self.control.nested;
        match key {
            "runner" if !g.hidden && g.install.runner.platform().is_some() => {
                return self.open_runner(&g, false);
            }
            "layout" => return self.open_layout(Some(id.into())),
            "saves" => return self.open_saves(&g),
            "folder" => return self.open(role, Route::Files(Some(g.install.root))),
            "prefix" => {
                return self.open(
                    role,
                    Route::Files(Some(self.paths.prefixes.join(id).join("pfx"))),
                )
            }
            "metadata" => return self.game_action(id, GameAction::Metadata),
            "hide" => return self.push(role, View::Remove(id.into())),
            "move-default" => return self.game_action(id, GameAction::Relocate),
            "move-other" => return self.begin_transfer(g.install.id),
            "steam" => return self.steam(),
            "install" if offer_install && role == GAME => {
                let view = View::SteamInstall {
                    id: id.into(),
                    app: g.steam.context("missing Steam app")?,
                    position: g.install.position_version,
                    root: self.monitor.catalog.steam_root.clone(),
                };
                return self.push(role, view);
            }
            "steam.install"
                if matches!(self.pages.view(role),
                Some(View::SteamInstall { id: ref owner, .. }) if owner == id) =>
            {
                self.install_steam(&g)?;
                return self.pop(role);
            }
            "install" | "steam.install" => {
                self.inform("安装状态已变化，请重新检查");
                return self.render_page(role);
            }
            "back" => return self.pop_back(role),
            "remove" => {
                if self.pages.view(role) != Some(View::Remove(id.into())) {
                    return Ok(());
                }
                if self.tasks.present(id)
                    || self.pending_launch.contains_key(id)
                    || self.dispatched.contains(id)
                {
                    self.inform("请先退出游戏");
                    return Ok(());
                }
                if self.workflow.editing(&g.install.id) {
                    self.inform("请先结束资料编辑");
                    return Ok(());
                }
                let _guard = if g.steam.is_none() {
                    if self.pending_player.contains_key(id)
                        || self.archives.busy_for_repair(g.install.id)
                    {
                        self.inform("请等待此游戏的存档操作完成");
                        return Ok(());
                    }
                    match self.archives.removal_guard(g.install.id) {
                        Ok(guard) => Some(guard),
                        Err(_) => {
                            self.inform("无法确认存档状态，请先在存档页处理未完成的操作");
                            return Ok(());
                        }
                    }
                } else {
                    None
                };
                db::set_hidden(&self.db, id, true)?;
                self.reload()?;
                return if role == GAME {
                    self.back_from_app(role)
                } else {
                    self.pop(role)
                };
            }
            "profile" => {
                let profile = caps
                    .profiles
                    .get(value.parse::<usize>()?)
                    .context("unsupported performance profile")?;
                settings.performance.profile = Some(*profile);
            }
            "blur-task-preview" => settings.blur_task_preview = value.parse()?,
            "game-pause" => settings.pause = selected(PAUSE_MODES, &value)?,
            "fps" => settings.performance.frame_limit = selected(&caps.frame_limits, &value)?,
            "size" => settings.graphics.render_percent = selected(PERCENT, &value)?,
            "scaler" => settings.graphics.scaler = selected(&nested.scalers, &value)?,
            "filter" => settings.graphics.filter = selected(&nested.filters, &value)?,
            "reset" => settings.graphics = Default::default(),
            "runtime" => return self.start_review(role, &g),
            "locale" => {
                settings.locale = LOCALES
                    .get(value.parse::<usize>()?)
                    .context("invalid locale")?
                    .1
                    .into()
            }
            "args" => {
                if shlex::split(&value).is_none() {
                    self.inform("请补全启动参数中的引号");
                    return Ok(());
                }
                settings.args = value;
            }
            "cwd" => {
                if !std::path::Path::new(&value).components().all(|v| {
                    matches!(
                        v,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                }) {
                    self.inform("请使用游戏目录下的相对路径");
                    return Ok(());
                }
                settings.working_dir = value;
            }
            "java" => {
                if !value.is_empty() && !std::path::Path::new(&value).is_absolute() {
                    self.inform("请输入 Java 的绝对路径");
                    return Ok(());
                }
                settings.java = value;
            }
            _ => return Ok(()),
        }
        self.save_game(&g)?;
        if matches!(key, "fps" | "profile") {
            self.update_performance()?;
        }
        if key == "game-pause" {
            self.pause_preferences_changed()?;
        }
        self.render_page(role)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_protocol::{Artwork, Game, Maker};

    #[test]
    fn run_edits_require_the_same_field_installation_and_management_instance() {
        let mut pages = Pages::default();
        let view = View::Game("a".into(), GameTab::Run);
        let screen = |key: &str| {
            Page::new("game.a", "运行设置").fields([Field::new(key, "").edit(512).keep_edit()])
        };
        pages.bind_tool(GAME, "first", None);
        pages.replace_tool_root(GAME, view.clone()).unwrap();
        let old = pages.grant(GAME, view.clone(), screen("cwd"));
        let next = pages.grant(GAME, view.clone(), screen("cwd"));
        assert!(pages.authorize(GAME, old.revision, "cwd", "bin").is_some());
        let mut java = pages.grant(GAME, view.clone(), screen("java"));
        assert!(!next.preserves_edit(&java, "cwd"));
        assert!(pages
            .authorize(GAME, next.revision, "java", "/java")
            .is_none());
        pages.tool_wire(GAME, &mut java, SettingsMove::Replay);
        pages.bind_tool(GAME, "second", None);
        pages.replace_tool_root(GAME, view.clone()).unwrap();
        let mut same = pages.grant(GAME, view, screen("java"));
        pages.tool_wire(GAME, &mut same, SettingsMove::Replay);
        assert!(!java.preserves_edit(&same, "java"));
        assert!(pages
            .authorize(GAME, java.revision, "java", "/java")
            .is_none());
        let other = View::Game("b".into(), GameTab::Run);
        pages.replace_tool_root(GAME, other.clone()).unwrap();
        let mut page = screen("java");
        page.id = "game.b".into();
        pages.grant(GAME, other, page);
        assert!(pages
            .authorize(GAME, same.revision, "java", "/java")
            .is_none());
    }

    #[test]
    fn tabs_wrap_and_pointer_selection_requires_a_different_live_tab() {
        let mut p = Page::new("game.fixture", "fixture");
        p.tab_bar(&GameTab::LABELS, 2);
        assert!(p.accepts(p.revision, "tab-next", ""));
        assert!(p.accepts(p.revision, "step-0", ""));
        assert!(!p.accepts(p.revision, "step-2", ""));
        assert!(!p.accepts(p.revision, "step-3", ""));
        assert!(!p.accepts(p.revision, "step-1", "yes"));
        assert_eq!(GameTab::Install.select("tab-next"), Some(GameTab::Info));
        assert_eq!(GameTab::Info.select("tab-prev"), Some(GameTab::Install));
        assert_eq!(GameTab::Info.select("step-1"), Some(GameTab::Run));
        assert_eq!(GameTab::Run.select("step-1"), None);
        assert_eq!(GameTab::Run.select("step-3"), None);
    }

    #[test]
    #[ignore = "isolated Xvfb, network namespace and built Home"]
    fn storage_actor_game_menu_tabs_revoke_edits_and_hide_only_on_confirmation() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"));
        if !crate::test_process::isolated()? {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let game = super::super::disk_tests::publish(&mut core)?;
        let id = game.id();
        present_actor(&mut core, Role::Home)?;
        core.game_action(&id, GameAction::Menu)?;
        let menu = &core.pages.permits[&Role::Home].wire;
        assert_eq!(
            menu.fields
                .iter()
                .map(|f| f.key.as_str())
                .collect::<Vec<_>>(),
            ["favorite", "settings", "profile"]
        );
        assert!(!menu.field("profile").unwrap().value.is_empty());
        assert_eq!(menu.field("favorite").unwrap().control, Control::Action);
        for key in ["settings", "profile"] {
            assert_eq!(menu.field(key).unwrap().control, Control::Jump);
        }
        core.field(Role::Home, menu.revision, "settings", String::new())?;
        let task = present_actor(&mut core, GAME)?;
        let press = |core: &mut Core, key: &str| -> Result<()> {
            let page = core.game_permit_for_test();
            ensure!(
                page.accepts(page.revision, key, ""),
                "missing {key} on {}",
                page.id
            );
            core.field(GAME, page.revision, key, String::new())
        };
        let run = core.game_permit_for_test();
        assert_eq!(run.steps, GameTab::LABELS);
        assert_eq!(run.step, 1);
        assert!(!run.metadata_editor);
        assert!(core.game_editor_allowed(run.revision, "args"));
        let revision = run.revision;
        let entry = |core: &Core| {
            let mut wire = core.game_permit_for_test().clone();
            core.pages.tool_wire(GAME, &mut wire, SettingsMove::Replay);
            wire.management_navigation.unwrap().entry
        };
        let root = entry(&core);
        press(&mut core, "tab-prev")?;
        let info = core.game_permit_for_test();
        for key in ["saves", "metadata"] {
            assert_eq!(info.field(key).unwrap().control, Control::Jump);
        }
        assert!(!core.game_editor_allowed(revision, "args"));
        core.field(GAME, revision, "args", "stale".into())?;
        assert!(core.game(&id)?.options.args.is_empty());
        press(&mut core, "step-2")?;
        let install = core.game_permit_for_test();
        assert_eq!(entry(&core), root);
        assert!(core.pages.at_tool_root(GAME));
        assert!(
            install.field("repair-entry").is_some() && install.field("library-transfer").is_some()
        );
        assert!(install.field("patch").is_none() && install.field("saves").is_none());
        assert_eq!(install.field("folder").unwrap().control, Control::Jump);
        assert_eq!(
            install.field("repair-entry").unwrap().control,
            Control::Link
        );
        assert_eq!(install.field("hide").unwrap().control, Control::Action);
        let mut emu = game.clone();
        emu.install.runner = Runner::Emulated(wdeck_protocol::PlatformId::Switch2);
        let emulated = core.game_page(&emu, GameTab::Run);
        assert!(emulated.field("args").is_none() && emulated.field("locale").is_none());
        assert!(core
            .game_page(&emu, GameTab::Install)
            .field("runner")
            .is_some());
        press(&mut core, "hide")?;
        core.go(Role::Home.task())?;
        present_actor(&mut core, Role::Home)?;
        core.go(&task)?;
        present_actor(&mut core, GAME)?;
        assert_eq!(core.pages.view(GAME), Some(View::Remove(id.clone())));
        let stale = core.game_permit_for_test().revision;
        core.go(Role::Home.task())?;
        present_actor(&mut core, Role::Home)?;
        core.game_action(&id, GameAction::Menu)?;
        let menu = core.pages.permits[&Role::Home].wire.revision;
        core.field(Role::Home, menu, "settings", String::new())?;
        assert_eq!(present_actor(&mut core, GAME)?, task);
        assert_eq!(
            core.pages.view(GAME),
            Some(View::Game(id.clone(), GameTab::Run))
        );
        assert!(core.pages.at_tool_root(GAME));
        core.field(GAME, stale, "remove", String::new())?;
        assert!(!core.game(&id)?.hidden);
        press(&mut core, "step-2")?;
        press(&mut core, "hide")?;
        assert!(!core.game(&id)?.hidden);
        press(&mut core, "back")?;
        assert_eq!(
            core.pages.view(GAME),
            Some(View::Game(id.clone(), GameTab::Install))
        );
        press(&mut core, "hide")?;
        press(&mut core, "remove")?;
        assert!(core.game(&id)?.hidden);
        present_actor(&mut core, Role::Home)?;
        assert!(!core.known_task(&task));
        core.game_action(&id, GameAction::Restore)?;
        assert!(!core.game(&id)?.hidden);
        let mut unavailable = core.game(&id)?;
        unavailable.available = false;
        core.open_game_management(&unavailable)?;
        present_actor(&mut core, GAME)?;
        assert_eq!(
            core.pages.view(GAME),
            Some(View::Game(id, GameTab::Install))
        );
        Ok(())
    }

    #[test]
    fn pause_choices_round_trip_and_reject_stale_indices() {
        for (i, mode) in [None, Some(PauseMode::Auto), Some(PauseMode::Manual)]
            .into_iter()
            .enumerate()
        {
            let Control::Choice { items, index } = game_pause_field(mode).control else {
                panic!("expected pause choices");
            };
            assert_eq!(items, ["跟随设置", "冻结", "不冻结"]);
            assert_eq!(index, i);
            assert_eq!(selected(PAUSE_MODES, &i.to_string()).unwrap(), mode);
        }
        assert!(selected(PAUSE_MODES, "3").is_err());
    }

    #[test]
    fn details_keep_the_cover_logo_and_original_date_precision() {
        let mut game = Game {
            category: "RPG".into(),
            aliases: vec!["Alias".into()],
            makers: ["Studio A", "Studio B"]
                .into_iter()
                .map(|name| Maker {
                    name: name.into(),
                    ..Default::default()
                })
                .collect(),
            art: Artwork {
                cover: "cover".into(),
                logo: "logo".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut page = Page::default();
        describe_catalog(&mut page, &game, "2023-02");
        assert_eq!(page.note, "Studio A · Studio B");
        assert_eq!(page.art, "cover");
        assert_eq!(page.logo, "logo");
        assert!(page.fields.iter().any(|f| f.value == "角色扮演"));
        assert!(page.fields.iter().any(|f| f.value == "2023-02"));
        game.art.cover.clear();
        let mut page = Page::default();
        describe_catalog(&mut page, &game, "");
        assert_eq!(page.art, "logo");
        assert!(page.logo.is_empty());
        assert!(page.fields.iter().all(|f| f.key != "released"));
    }
}
