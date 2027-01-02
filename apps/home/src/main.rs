mod applications;
mod catalog;
mod library;
use applications::{AppGrid, CELL_WIDTH, HEADING_HEIGHT, ROW_HEIGHT};
use library::{can_stop, GameTarget, Gesture, HeroAction, Library, FILTERS, SORTS};
use std::time::Instant;
use wdeck_home::tiles::Slots;
use wdeck_protocol::*;
use wdeck_ui::game_grid::cover;
use wdeck_ui::slint::{Model, SharedString};
use wdeck_ui::{
    hints, operation_hints, scroll::Surface, Action, Context, Cover, OperationHint, Panel, Size,
};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run_with(application)
}

fn application(role: Role) -> anyhow::Result<Box<dyn wdeck_ui::Application>> {
    match role {
        Role::Home => Ok(Box::new(Home::default())),
        Role::App(kind) => Ok(Box::new(wdeck_home::Management::new(kind))),
        _ => anyhow::bail!("wrong UI role"),
    }
}

// Resolve only the current identities. A late decode can warm the cache but
// cannot replace either page's newer selection.
fn update_backdrop(c: &mut Context, w: &wdeck_ui::Deck, art: &Artwork, grid: bool) {
    let Some(image) = c.backdrop(art) else { return };
    let blend = if grid {
        w.get_grid_blend()
    } else {
        w.get_blend()
    };
    let visible = match (grid, blend) {
        (true, true) => w.get_grid_hero(),
        (true, false) => w.get_grid_previous(),
        (false, true) => w.get_hero(),
        (false, false) => w.get_previous(),
    };
    if visible == image {
        return;
    }
    match (grid, !blend) {
        (true, true) => w.set_grid_hero(image),
        (true, false) => w.set_grid_previous(image),
        (false, true) => w.set_hero(image),
        (false, false) => w.set_previous(image),
    }
    if grid {
        w.set_grid_blend(!blend);
    } else {
        w.set_blend(!blend);
    }
}

struct Home {
    lib: Library,
    hero_target: Option<GameTarget>,
    indexer: Option<catalog::Indexer>,
    library_failed: bool,
    apps_failed: bool,
    favorites: Library,
    blurred_apps: Vec<String>,
    tab: usize,
    system: Panel,
    app_grid: AppGrid,
    pending: String,
    layout: String,
    maker_choices: Vec<(String, String)>,
    task_rows: std::collections::HashMap<String, usize>,
    prefetch: Prefetch,
}
impl Default for Home {
    fn default() -> Self {
        prepare_search();
        let system = Panel::new(
            Page::new("system", "系统").style(Style::Tiles).fields([
                Field::new("layouts", "按键布局管理")
                    .jump()
                    .note("默认布局、按键预设与摇杆速度")
                    .glyph("gamepad"),
                Field::new("updates", "更新")
                    .jump()
                    .note("Armada、Steam 与运行器")
                    .glyph("update"),
                Field::new("files", "文件管理")
                    .jump()
                    .note("本地文件、移动设备与网络存储")
                    .glyph("folder"),
                Field::new("system", "系统设置")
                    .jump()
                    .note("网络、显示、声音与电源")
                    .glyph("settings"),
                Field::new("disk", "存储管理")
                    .jump()
                    .note("卷容量、游戏与存档占用")
                    .glyph("storage"),
                Field::new("gallery", Role::App(ManagementKind::Gallery).caption())
                    .jump()
                    .note("查看、分享与管理截图和视频")
                    .glyph("gallery"),
                Field::new("downloads", Role::App(ManagementKind::Downloads).caption())
                    .jump()
                    .note("添加链接与管理下载")
                    .glyph("download"),
            ]),
        );
        let mut favorites = Library::default();
        favorites.favorite = true;
        Self {
            lib: Library::default(),
            hero_target: None,
            indexer: None,
            library_failed: false,
            apps_failed: false,
            favorites,
            blurred_apps: vec![],
            tab: 1,
            system,
            app_grid: AppGrid::default(),
            pending: String::new(),
            layout: String::new(),
            maker_choices: Vec::new(),
            task_rows: Default::default(),
            prefetch: Default::default(),
        }
    }
}
fn play_navigation(game: &Game) -> Option<Navigation> {
    match game.primary_action() {
        GameAction::Details | GameAction::ImportTask | GameAction::Runner(_) => {
            Some(Navigation::Jump)
        }
        _ => None,
    }
}

fn prefetchable(g: &Game) -> bool {
    g.task.is_some()
        && !g.importing()
        && g.runner != Runner::Steam
        && g.available
        && !g.hidden
        && !g.state.running
        && !g.state.starting
        && !g.state.paused
}

#[derive(Default)]
struct Prefetch {
    selected: String,
    due: Option<Instant>,
    timer: wdeck_ui::slint::Timer,
}
impl Prefetch {
    fn clear(&mut self) {
        if !self.selected.is_empty() {
            self.timer.stop();
            self.selected.clear();
            self.due = None;
        }
    }

    fn observe(&mut self, c: &mut Context, target: Option<&str>) {
        use wdeck_ui::slint::TimerMode;
        let Some(id) = target else {
            self.clear();
            return;
        };
        let now = Instant::now();
        if self.selected != id {
            self.selected.clear();
            self.selected.push_str(id);
            self.due = Some(now + std::time::Duration::from_millis(350));
            self.timer.stop();
        }
        if let Some(due) = self.due {
            if now >= due {
                self.due = None;
                c.send(Command::PrefetchGame { id: id.into() });
            } else if !self.timer.running() {
                self.timer
                    .start(TimerMode::SingleShot, due - now, wdeck_ui::request_render);
            }
        }
    }
}

impl Home {
    fn install_games(&mut self, games: Vec<Game>) -> (bool, bool) {
        self.library_failed = false;
        self.apps_failed = false;
        if let Some(indexer) = &mut self.indexer {
            indexer.cancel();
        }
        self.task_rows = games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.task.is_some())
            .map(|(i, g)| (g.id.clone(), i))
            .collect();
        let catalog = self.lib.games.borrow().replace(games);
        (
            self.lib.project(Some(catalog.clone())),
            self.favorites.project(Some(catalog)),
        )
    }

    fn update_task(&mut self, id: String, task: Option<GameTask>) {
        if self.library_failed {
            return;
        }
        let mut catalog = self.lib.games.borrow_mut();
        let Some(&index) = self.task_rows.get(&id).or_else(|| catalog.by_id.get(&id)) else {
            return;
        };
        // Only a full Library event may promote an import to an installation.
        if catalog.rows[index].importing() != task.as_ref().is_some_and(GameTask::importing) {
            return;
        }
        if task.is_some() {
            self.task_rows.insert(id, index);
        } else {
            self.task_rows.remove(&id);
        }
        catalog.rows[index].task = task;
    }

    fn update_state(&mut self, id: &str, state: GameState) {
        if !self.library_failed && self.lib.games.borrow_mut().set_state(id, state) {
            self.lib.state_changed(id);
            self.favorites.state_changed(id);
        }
    }

    fn visit(&mut self, id: &str, at: i64) -> (bool, bool) {
        if self.library_failed {
            return (false, false);
        }
        let index = self.lib.games.borrow_mut().visit(id, at);
        index.map_or((false, false), |i| {
            (self.lib.promote(i), self.favorites.promote(i))
        })
    }

    fn failed(&self) -> bool {
        match self.tab {
            0 => self.apps_failed,
            1 | 2 => self.library_failed,
            _ => false,
        }
    }

    fn snapshot_failed(&mut self, library: bool) {
        self.apps_failed = true;
        if library {
            self.library_failed = true;
            self.lib.cancel();
            self.favorites.cancel();
            self.prefetch.clear();
        }
    }

    fn resolve_search(&mut self) {
        if !self.library_failed && matches!(self.tab, 1 | 2) && self.current().pending {
            let current = self.current().games.clone();
            let catalog = current.borrow();
            if catalog.search.iter().any(|s| s.get().is_none()) {
                self.indexer
                    .get_or_insert_with(catalog::Indexer::new)
                    .request(&catalog);
                return;
            }
            self.current().project(None);
        }
        if let Some(indexer) = &mut self.indexer {
            indexer.cancel();
        }
    }

    fn current(&mut self) -> &mut Library {
        if self.tab == 2 {
            &mut self.favorites
        } else {
            &mut self.lib
        }
    }
    fn go(&mut self, tab: usize) {
        self.current().cancel();
        self.tab = tab.min(3);
        self.layout.clear();
        self.maker_choices.clear();
    }
    fn update_applications(
        &mut self,
        c: &mut Context,
        apps: Vec<Application>,
        blurred_apps: Vec<String>,
    ) {
        self.blurred_apps = blurred_apps;
        let changed = self.app_grid.replace(apps);
        self.sync_application_tiles(c, changed);
    }
    fn sync_application_tiles(&self, c: &mut Context, changed: bool) {
        if changed && self.tab == 0 {
            c.cancel_scroll(Surface::Applications);
            // A tile can move away and back between press and release.
            // Leave any foreground settings sheet or dialog alone.
            if !c.w.get_subpage() && !c.w.get_modal() {
                c.w.set_dialog_context(c.w.get_dialog_context().wrapping_add(1));
            }
        }
    }
    fn library_menu(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        self.layout = "library".into();
        c.show(
            Page::new("library", "游戏库").style(Style::Dialog).fields([
                Field::new("add", "添加游戏").jump().glyph("add"),
                Field::new("sort", "排序").menu().glyph("sort"),
                Field::new("filter", "筛选").child().glyph("filter"),
                Field::new("search", "搜索游戏").glyph("search").action(),
                Field::new("clear", "清除搜索与筛选")
                    .glyph("all")
                    .action()
                    .off(!self.current().filtered()),
                Field::new("hidden", "已隐藏的游戏").child().glyph("hidden"),
                Field::new("storage", "游戏库管理").jump().glyph("storage"),
                Field::new("steam-list", "Steam 游戏清单")
                    .jump()
                    .glyph("steam"),
            ]),
        );
    }
    fn options(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        if let Some(game) = l.select().filter(|g| !g.importing()) {
            c.send(Command::Game {
                id: game.id.clone(),
                action: GameAction::Menu,
            });
        }
    }
    fn choose(&mut self, c: &mut Context, sort: bool) {
        self.layout = if sort { "sort" } else { "filter" }.into();
        let lib = self.current();
        let (names, index) = if sort {
            (SORTS, lib.sort)
        } else {
            (FILTERS, lib.filter)
        };
        let mut p = Page::new("order", if sort { "排序方式" } else { "筛选游戏" })
            .style(Style::Dialog)
            .fields(names.into_iter().enumerate().map(|(i, name)| {
                Field::new(i.to_string(), name)
                    .value(if i == index { "✓" } else { "" })
                    .action()
            }));
        p.cursor = index.to_string();
        if !sort {
            p.push(
                Field::new("platform", "游戏平台").choice(
                    std::iter::once("全部平台").chain(PlatformId::ALL.iter().map(|id| id.label())),
                    PlatformId::ALL
                        .iter()
                        .position(|id| Some(*id) == lib.platform)
                        .map_or(0, |i| i + 1),
                ),
            );
            p.push(
                Field::new("category", "游戏类型")
                    .menu()
                    .value(if lib.category.is_empty() {
                        "全部类型"
                    } else {
                        category_name(&lib.category)
                    }),
            );
            p.push(
                Field::new("maker", "制作组")
                    .menu()
                    .value(lib.maker.as_ref().map_or("全部制作组", |(_, name)| name)),
            );
            p.push(
                Field::new("clear", "清除搜索与筛选")
                    .action()
                    .off(!lib.filtered()),
            );
        }
        c.show(p);
    }

    fn category_filter(&mut self, c: &mut Context) {
        self.layout = "category".into();
        let current = &self.current().category;
        let mut page = Page::new("category", "按游戏类型筛选").style(Style::Dialog);
        for &(code, name) in std::iter::once(&("", "全部类型")).chain(GAME_CATEGORIES) {
            let key = format!("type-{code}");
            if current == code {
                page.cursor.clone_from(&key);
            }
            let label = if code.is_empty() {
                name.to_owned()
            } else {
                format!("{name} · {code}")
            };
            page.push(
                Field::new(key, label)
                    .value(if current == code { "✓" } else { "" })
                    .action(),
            );
        }
        c.show(page);
    }

    fn maker_filter(&mut self, c: &mut Context, start: Option<usize>) {
        const LIMIT: usize = 24;
        self.layout = "maker".into();
        let selected = self.current().maker.clone();
        if start.is_none() {
            self.maker_choices = self.current().maker_options();
        }
        let index = selected
            .as_ref()
            .and_then(|(id, _)| self.maker_choices.iter().position(|(k, _)| k == id));
        let first = start.unwrap_or_else(|| index.unwrap_or(0) / LIMIT * LIMIT);
        let mut page = Page::new("maker", "按制作组筛选").style(Style::Dialog);
        page.push(
            Field::new("all", "全部制作组")
                .value(if selected.is_none() { "✓" } else { "" })
                .action(),
        );
        if first >= LIMIT {
            page.push(Field::new(format!("page-{}", first - LIMIT), "上一页").action());
        }
        for (i, (_, name)) in self
            .maker_choices
            .iter()
            .enumerate()
            .skip(first)
            .take(LIMIT)
        {
            let key = format!("maker-{i}");
            if Some(i) == index || (start.is_some() && i == first) {
                page.cursor.clone_from(&key);
            }
            page.push(
                Field::new(key, name)
                    .value(if Some(i) == index { "✓" } else { "" })
                    .action(),
            );
        }
        if first + LIMIT < self.maker_choices.len() {
            page.push(Field::new(format!("page-{}", first + LIMIT), "下一页").action());
        }
        c.show(page);
    }
    fn changed(&mut self, c: &mut Context, key: &str, value: String) {
        if key == "query" {
            let l = self.current();
            l.conditions(value, l.filter);
            return;
        }
        match self.layout.as_str() {
            "filter" if key == "platform" => {
                if let Some(index) = value
                    .parse::<usize>()
                    .ok()
                    .filter(|&i| i <= PlatformId::ALL.len())
                {
                    let platform = index.checked_sub(1).map(|i| PlatformId::ALL[i]);
                    self.current().platform_condition(platform);
                }
            }
            "filter" if key == "category" => self.category_filter(c),
            "filter" if key == "maker" => self.maker_filter(c, None),
            "filter" if key == "clear" => self.current().clear_conditions(),
            "category" => {
                if let Some(code) = key.strip_prefix("type-").filter(|code| {
                    code.is_empty() || GAME_CATEGORIES.iter().any(|(name, _)| name == code)
                }) {
                    self.current().category_condition(code.to_owned());
                }
                self.layout.clear();
            }
            "maker" => {
                if let Some(first) = key
                    .strip_prefix("page-")
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&i| i < self.maker_choices.len())
                {
                    self.maker_filter(c, Some(first));
                    return;
                }
                if key == "all" {
                    self.current().maker_condition(None);
                } else if let Some(maker) = key
                    .strip_prefix("maker-")
                    .and_then(|s| s.parse::<usize>().ok())
                    .and_then(|i| self.maker_choices.get(i))
                    .cloned()
                {
                    self.current().maker_condition(Some(maker));
                }
                self.maker_choices.clear();
                self.layout.clear();
            }
            "sort" | "filter" => {
                let sort = self.layout == "sort";
                let l = self.current();
                let index = key.parse::<usize>().unwrap_or(0).min(3);
                if sort {
                    l.sort = index;
                    l.project(None);
                    l.top = false;
                    l.reveal();
                } else {
                    l.conditions(l.query.clone(), index);
                }
            }
            "library" => match key {
                "add" => c.send(Command::Open(Route::Add)),
                "search" => self.search(c),
                "sort" => self.choose(c, true),
                "filter" => self.choose(c, false),
                "hidden" => c.send(Command::Open(Route::Hidden)),
                "clear" => self.current().clear_conditions(),
                "storage" => c.send(Command::Open(Route::Storage)),
                "steam-list" => c.send(Command::Open(Route::SteamList)),
                _ => {}
            },
            "app" => {
                let Some(app) = self.app_grid.tile().filter(|app| app.id == self.pending) else {
                    return;
                };
                let Ok(enabled) = value.parse::<bool>() else {
                    return;
                };
                let id = app.id.clone();
                match key {
                    "frequent" => c.send(Command::ShowInFrequent { id, show: enabled }),
                    "blur" => c.send(Command::PreviewBlur {
                        id,
                        blurred: enabled,
                    }),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    fn search(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        c.edit("query", "搜索游戏或制作组", &l.query, 120, false);
    }
    fn launch(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        if l.pending {
            return;
        }
        if l.library_entry() {
            l.open_grid();
        } else if let Some(g) = l.select().map(|g| (g.id.clone(), g.primary_action())) {
            let command = Command::Game {
                id: g.0,
                action: g.1,
            };
            self.draw_library(c);
            c.send(command);
        } else if l.filtered() {
            l.clear_conditions();
        } else if self.tab == 2 {
            self.go(1)
        } else {
            c.send(Command::Open(Route::Add));
        }
    }
    fn stop(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        if let Some(game) = l.select().filter(|game| can_stop(game)) {
            c.send(Command::Game {
                id: game.id.clone(),
                action: GameAction::Stop,
            });
        }
    }
    fn tile(&mut self, c: &mut Context, key: Option<&str>, context: bool) {
        if self.tab == 0 {
            if key.is_some_and(|id| !self.app_grid.locate(id)) {
                return;
            }
            let Some(tile) = self.app_grid.tile() else {
                return;
            };
            let key = tile.id.as_str();
            if context {
                self.layout = "app".into();
                self.pending = key.into();
                c.show(
                    Page::new("app", &tile.title).style(Style::Dialog).fields([
                        Field::new("frequent", "显示在常用").toggle(tile.frequent),
                        Field::new("blur", "模糊后台预览")
                            .toggle(self.blurred_apps.iter().any(|id| id == key)),
                    ]),
                );
            } else {
                let command = if key == STEAM_APP_ID {
                    Command::Open(Route::Steam)
                } else {
                    Command::LaunchApplication { id: key.into() }
                };
                self.draw_apps(c);
                c.send(command);
            }
        } else if self.tab == 3 && !context {
            if key.is_some_and(|id| !self.system.locate(id)) {
                return;
            }
            let Some(row) = self.system.field() else {
                return;
            };
            c.send(Command::Open(match row.key.as_str() {
                "layouts" => Route::Layouts,
                "updates" => Route::Updates,
                "system" => Route::System,
                "files" => Route::Files(None),
                "disk" => Route::Disk,
                "gallery" => Route::Gallery,
                "downloads" => Route::Downloads,
                _ => return,
            }));
        }
    }
    fn go_back(&mut self) -> bool {
        if matches!(self.tab, 1 | 2) && self.current().filtered() {
            self.current().clear_conditions();
        } else if self.tab != 1 {
            self.go(1);
        } else if self.lib.hero_action().is_some() {
            self.lib.nav(Nav::B);
        } else if !self.lib.top && !self.lib.featured.is_empty() {
            self.lib.nav(Nav::Lt);
        } else {
            return false;
        }
        true
    }

    fn reversing_library(&self, c: &Context) -> bool {
        if self.tab != 1 || !self.lib.top {
            return false;
        }
        let view = c.w.get_painted_library();
        view.valid
            && !view.favorites
            && view.progress > 0.
            && view.input_context == c.w.get_dialog_context()
    }

    fn nav(&mut self, c: &mut Context, n: Nav) {
        match n {
            Nav::Lb => self.go(self.tab.saturating_sub(1)),
            Nav::Rb => self.go(self.tab + 1),
            Nav::B => {
                if !self.go_back() {
                    c.send(Command::Open(Route::Power));
                }
            }
            _ if self.tab == 0 || self.tab == 3 => match n {
                Nav::A => self.tile(c, None, false),
                Nav::Y if self.tab == 0 => self.tile(c, None, true),
                Nav::X if self.tab == 0 => {
                    let changed = self.app_grid.toggle();
                    if self.app_grid.all {
                        c.send(Command::Refresh);
                    }
                    self.sync_application_tiles(c, changed);
                }
                Nav::X if self.tab == 3 => c.send(Command::Open(Route::Power)),
                _ => {
                    if self.tab == 0 {
                        self.app_grid.nav(n);
                    } else {
                        self.system.step(n);
                    }
                }
            },
            Nav::A if self.current().hero_action() == Some(HeroAction::Options) => self.options(c),
            Nav::A if self.current().hero_action() == Some(HeroAction::Stop) => self.stop(c),
            Nav::A => self.launch(c),
            Nav::Select => self.stop(c),
            Nav::X => self.library_menu(c),
            Nav::Y => self.options(c),
            Nav::Search => self.search(c),
            Nav::Down | Nav::Rt if self.tab == 1 && self.lib.top => {
                self.lib.navigate(n, self.reversing_library(c));
            }
            _ => self.current().nav(n),
        }
    }
    fn sync_hero_target(&mut self, w: &wdeck_ui::Deck) {
        // Advance on every change, even if two updates precede one paint.
        let hero = (self.tab == 1 && self.lib.top && !self.library_failed)
            .then(|| self.lib.select())
            .flatten();
        let changed = match (self.hero_target.as_ref(), hero.as_deref()) {
            (Some(old), Some(game)) => !old.matches(game) || w.get_play() != game.action(),
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.hero_target = hero.as_deref().map(GameTarget::new);
            w.set_hero_press_generation(w.get_hero_press_generation().wrapping_add(1));
        }
    }

    fn draw_library(&mut self, c: &mut Context) {
        let n = self.tab;
        let (width, height) = c.dimensions();
        let l = if n == 2 {
            &mut self.favorites
        } else {
            &mut self.lib
        };
        l.resize(width, height);
        let w = c.w.clone_strong();
        let filter = l.filter_label();
        let catalog = l.games.borrow();
        let games = &catalog.rows;
        w.set_library_searching(l.pending);
        if n == 2 {
            w.set_favorite_count(l.grid.len() as i32);
            w.set_favorite_columns(l.view.columns as i32);
            w.set_favorite_current(l.view.index as i32);
            w.set_favorite_dragging(l.dragged);
            w.set_favorite_focus_direct(l.direct);
            w.set_favorite_scroll(l.view.scroll);
            w.set_favorite_sort(SORTS[l.sort].into());
            w.set_favorite_filter(filter.into());
            w.set_favorite_condition(l.filtered());
            w.set_favorite_query(l.query.as_str().into());
        } else {
            w.set_count(l.grid.len() as i32);
            w.set_columns(l.view.columns as i32);
            w.set_featured_index(l.featured_index as i32);
            w.set_current(l.view.index as i32);
            w.set_top(l.top);
            w.set_hero_focus(
                match l.hero_action() {
                    Some(HeroAction::Play) => "play",
                    Some(HeroAction::Options) => "options",
                    Some(HeroAction::Stop) => "stop",
                    None => "",
                }
                .into(),
            );
            w.set_have_featured(!l.featured.is_empty());
            w.set_dragging(l.dragged);
            w.set_library_focus_direct(l.direct);
            w.set_displacement(l.snap);
            w.set_scroll(l.view.scroll);
            w.set_shift(l.shift);
            w.set_sort(SORTS[l.sort].into());
            w.set_filter(filter.into());
            w.set_condition(l.filtered());
            w.set_query(l.query.as_str().into());
        }
        let featured = l.featured.get(l.featured_index).and_then(|&i| games.get(i));
        c.library_navigation(featured.and_then(play_navigation), Navigation::Jump);
        if n != 2 {
            if let Some(g) = featured {
                w.set_name(g.name.as_str().into());
                w.set_play(g.action().into());
                w.set_game_paused(g.state.paused);
                w.set_game_stoppable(can_stop(g));
                w.set_info(if let Some(task) = g.task.as_ref() {
                    format!("{}   ·   {}", task.label(), g.origin()).into()
                } else if g.developer.is_empty() {
                    SharedString::from(g.origin())
                } else {
                    format!("{}   ·   {}", g.developer, g.origin()).into()
                });
                w.set_hero_import(g.importing());
                w.set_game_icon(c.image(&g.art.icon, Size::Icon));
                let (logo, shade) = c.game_logo(g);
                w.set_logo_shade(shade);
                w.set_game_logo(logo);
            } else {
                w.set_hero_import(false);
                w.set_name("游戏库".into());
                w.set_play("打开游戏库".into());
                w.set_game_paused(false);
                w.set_game_stoppable(false);
                w.set_info(format!("{} 款游戏", l.grid.len()).into());
                w.set_game_icon(Default::default());
                w.set_game_logo(Default::default());
                w.set_logo_shade(Default::default());
            }
            w.set_library_entry(l.library_entry());
            let blank = Artwork::default();
            update_backdrop(c, &w, featured.map_or(&blank, |g| &g.art), false);
            let grid = l.grid.get(l.view.index).map(|&i| &games[i]);
            update_backdrop(c, &w, grid.map_or(&blank, |g| &g.art), true);
        }
        let status = l
            .grid
            .get(l.view.index)
            .and_then(|&i| {
                let game = &games[i];
                Some(format!(
                    "{}   ·   {}",
                    game.task.as_ref()?.label(),
                    game.name
                ))
            })
            .unwrap_or_default();
        if n == 2 {
            w.set_favorite_task(status.into());
        } else {
            w.set_grid_task(status.into());
        }
        let mut tile = |index, idx: usize, old: Option<&Cover>| {
            cover(index, &games[idx], old, |path, size| c.image(path, size))
        };
        if n != 2 {
            Slots::Linear.sync(
                w.get_featured(),
                l.featured_window(),
                |i, old| match l.featured.get(i) {
                    Some(&idx) => tile(i as i32, idx, old),
                    None => {
                        let entry = Cover {
                            index: i as i32,
                            title: "游戏库".into(),
                            detail: format!("{} 款游戏", l.grid.len()).into(),
                            ..Default::default()
                        };
                        (old != Some(&entry)).then_some(entry)
                    }
                },
                |rows| w.set_featured(rows),
            );
        }
        let window = l.window();
        w.set_library_grid_first(window.start as i32);
        let project = |i: usize, old: Option<&Cover>| tile(i as i32, l.grid[i], old);
        if n == 2 {
            Slots::Grid.sync(w.get_favorite_grid(), window, project, |rows| {
                w.set_favorite_grid(rows)
            });
        } else {
            Slots::Grid.sync(w.get_grid(), window, project, |rows| w.set_grid(rows));
        }
        operation_hints(
            &w,
            [
                OperationHint::new(
                    Nav::Lt,
                    if l.top {
                        "回到最左"
                    } else {
                        "接下来玩"
                    },
                )
                .visible(l.can_jump_featured()),
                OperationHint::new(Nav::B, "清除条件").visible(l.filtered() && !l.grid.is_empty()),
                OperationHint::new(Nav::X, "游戏库菜单"),
                OperationHint::new(Nav::Y, "游戏菜单")
                    .visible(l.select().is_some_and(|g| !g.importing()) && !l.top),
                OperationHint::new(Nav::A, l.select().as_deref().map_or("", Game::action))
                    .visible(!l.top && l.select().is_some_and(|g| g.task.is_some())),
                OperationHint::new(Nav::Select, "停止游戏")
                    .visible(!l.top && l.select().as_deref().is_some_and(can_stop)),
            ],
        );
    }

    fn draw_apps(&mut self, c: &mut Context) {
        let (width, height) = c.dimensions();
        self.app_grid.resize(width, height);
        let w = c.w.clone_strong();
        w.set_application_ease(
            !c.scrolling(Surface::Applications)
                && w.get_application_columns() == self.app_grid.columns as i32
                && (w.get_application_scroll() - self.app_grid.scroll).abs() <= 2.,
        );
        w.set_application_title(
            if self.app_grid.all {
                "所有应用"
            } else {
                "常用应用"
            }
            .into(),
        );
        w.set_application_columns(self.app_grid.columns as i32);
        w.set_application_current(self.app_grid.selected as i32);
        w.set_application_scroll(self.app_grid.scroll);
        w.set_application_cell_width(CELL_WIDTH);
        w.set_application_row_height(ROW_HEIGHT);
        w.set_application_heading_height(HEADING_HEIGHT);
        let window = self.app_grid.window();
        w.set_application_first(window.start as i32);
        Slots::Linear.sync(
            w.get_application_items(),
            window,
            |i, old| {
                let tile = self.app_grid.at(i);
                applications::line(
                    tile,
                    old,
                    c.desktop_icon(&tile.icon, tile.id == STEAM_APP_ID),
                )
            },
            |rows| w.set_application_items(rows),
        );
    }
}
use wdeck_ui::slint::ComponentHandle;
impl wdeck_ui::Application for Home {
    fn scroll(&mut self, surface: Surface, pixels: f32) -> bool {
        match (self.tab, surface) {
            (0, Surface::Applications) => {
                let old = self.app_grid.scroll;
                self.app_grid.scroll_by(pixels);
                self.app_grid.scroll != old
            }
            (1 | 2, Surface::LibraryGrid | Surface::LibraryFeatured) => {
                self.current().scroll(surface, pixels)
            }
            (3, Surface::Sheet) => self.system.pan(pixels, true),
            _ => false,
        }
    }

    fn finish_scroll(&mut self, surface: Surface) {
        if matches!(surface, Surface::LibraryGrid | Surface::LibraryFeatured) {
            self.current().finish_scroll(surface);
        }
    }

    fn handle(&mut self, c: &mut Context, ev: Action) {
        // The cover models are updated in place. Do not combine the old
        // frame with new installation IDs or commands before a fresh draw.
        if matches!(
            ev,
            Action::Receive(
                Event::Library { .. }
                    | Event::SnapshotFailed { .. }
                    | Event::GameState { .. }
                    | Event::GameVisited { .. }
            ) | Action::Resize
        ) && c.w.get_painted_library().valid
        {
            c.w.set_painted_library(Default::default());
            if c.w.get_active() {
                c.w.window().request_redraw();
            }
        }
        match ev {
            Action::Receive(Event::Library {
                games,
                apps,
                blurred_apps,
                ..
            }) => {
                c.sync_logo_assets(&games);
                let (library_interrupted, favorites_interrupted) = self.install_games(games);
                self.update_applications(c, apps, blurred_apps);
                match self.tab {
                    1 if library_interrupted => {
                        c.cancel_scroll(Surface::LibraryGrid);
                        c.cancel_scroll(Surface::LibraryFeatured);
                    }
                    2 if favorites_interrupted => c.cancel_scroll(Surface::LibraryGrid),
                    _ => {}
                }
            }
            Action::Receive(Event::SnapshotFailed { library }) => {
                self.snapshot_failed(library);
                c.cancel_scroll(Surface::Applications);
                if library {
                    c.cancel_scroll(Surface::LibraryGrid);
                    c.cancel_scroll(Surface::LibraryFeatured);
                }
            }
            Action::Receive(Event::Applications {
                apps, blurred_apps, ..
            }) => {
                self.apps_failed = false;
                self.update_applications(c, apps, blurred_apps);
            }
            Action::Receive(Event::ApplicationVisited { id, at }) if !self.apps_failed => {
                let changed = self.app_grid.visit(&id, at);
                self.sync_application_tiles(c, changed);
            }
            Action::Receive(Event::GameTask { id, task }) => self.update_task(id, task),
            Action::Receive(Event::GameState { id, state }) => {
                self.update_state(&id, state);
            }
            Action::Receive(Event::GameVisited { id, at }) => {
                let (library_interrupted, favorites_interrupted) = self.visit(&id, at);
                match self.tab {
                    1 if library_interrupted => {
                        c.cancel_scroll(Surface::LibraryGrid);
                        c.cancel_scroll(Surface::LibraryFeatured);
                    }
                    2 if favorites_interrupted => c.cancel_scroll(Surface::LibraryGrid),
                    _ => {}
                }
            }
            Action::Receive(Event::HomeTab(tab)) => {
                c.clear();
                self.pending.clear();
                self.go(tab as usize);
            }
            Action::Receive(Event::Activation { active: false, .. } | Event::Page(_))
            | Action::WindowBlur => {
                self.prefetch.clear();
                self.current().cancel();
            }
            Action::Nav(Nav::A) if self.failed() => c.send(Command::ReloadCatalog {
                library: self.tab != 0,
            }),
            Action::Custom(ref key) if self.failed() && key == "ReloadCatalog" => {
                c.send(Command::ReloadCatalog {
                    library: self.tab != 0,
                })
            }
            Action::Nav(n @ (Nav::Rb | Nav::Lb | Nav::B)) if self.failed() => self.nav(c, n),
            Action::Nav(_)
            | Action::Custom(_)
            | Action::Click(_)
            | Action::Context(_)
            | Action::Gesture(..)
            | Action::Wheel(..)
            | Action::Change(..)
                if self.failed() => {}
            Action::Nav(n) => self.nav(c, n),
            Action::Change(key, value) => self.changed(c, &key, value),
            Action::Dismiss if matches!(self.layout.as_str(), "category" | "maker") => {
                self.maker_choices.clear();
                self.choose(c, false);
            }
            Action::Tab(i) => self.go(i),
            Action::Click(id) => self.tile(c, Some(&id), false),
            Action::Context(id) => self.tile(c, Some(&id), true),
            Action::Gesture(op, x, y) if matches!(self.tab, 1 | 2) => {
                let mut view = c.w.get_painted_library();
                view.valid &= view.input_context == c.w.get_dialog_context();
                match self
                    .current()
                    .pointer_input(&view, &op, x, y, Instant::now())
                {
                    Some(Gesture::Navigate(nav)) => self.nav(c, nav),
                    Some(Gesture::Fling(surface, speed)) => {
                        if c.start_scroll(surface, speed) {
                            self.current().dragged = true;
                        } else {
                            self.finish_scroll(surface);
                        }
                    }
                    None => {}
                }
            }
            Action::Wheel(x, y) => {
                if matches!(self.tab, 1 | 2) {
                    let reversing = self.reversing_library(c);
                    self.current().wheel(x, y, reversing);
                } else if self.tab == 0 {
                    self.app_grid.scroll_by(-y);
                } else if y != 0. {
                    self.system.pan(-y, false);
                }
            }
            Action::Custom(s) => match s.as_str() {
                "HeroPlay" if self.tab == 1 && self.lib.top => self.launch(c),
                "HeroOptions" if self.tab == 1 && self.lib.top => self.options(c),
                "HeroStop" if self.tab == 1 && self.lib.top => self.stop(c),
                "Add" => c.send(Command::Open(Route::Add)),
                "Filter" => self.choose(c, false),
                "Sort" => self.choose(c, true),
                "Library" => self.go(1),
                "ClearConditions" if matches!(self.tab, 1 | 2) => self.current().clear_conditions(),
                "Exit" => c.send(Command::Open(Route::Power)),
                _ => {}
            },
            _ => {}
        }
    }
    fn render(&mut self, c: &mut Context) {
        let w = c.w.clone_strong();
        if w.get_tabs().row_count() == 0 {
            c.tabs(["应用", "游戏库", "收藏", "系统"]);
        }
        w.set_tab(self.tab as i32);
        w.set_page(self.tab == 3);
        self.resolve_search();
        self.sync_hero_target(&w);
        w.set_catalog_failed(self.failed());
        if self.failed() {
            hints(&w, &[(Nav::A, "重新加载")]);
            return;
        }
        match self.tab {
            0 => {
                self.draw_apps(c);
                operation_hints(
                    &w,
                    [
                        OperationHint::new(
                            Nav::X,
                            if self.app_grid.all {
                                "常用应用"
                            } else {
                                "所有应用"
                            },
                        ),
                        OperationHint::new(Nav::Y, "管理").visible(self.app_grid.tile().is_some()),
                    ],
                );
            }
            3 => {
                w.set_data(c.render_panel(&mut self.system, true));
                hints(&w, &[(Nav::A, "跳转"), (Nav::X, "电源")]);
            }
            _ => self.draw_library(c),
        }
        let selected = match self.tab {
            1 => Some(&self.lib),
            2 => Some(&self.favorites),
            _ => None,
        };
        let target = selected
            .filter(|l| !l.dragged && w.get_game_grid_active())
            .and_then(Library::select)
            .filter(|g| prefetchable(g));
        self.prefetch
            .observe(c, target.as_deref().map(|g| g.id.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_system_lists_files_gallery_and_downloads() {
        let mut home = Home::default();
        for _ in 0..2 {
            home.go(0);
            assert!(home.app_grid.tile().is_none());
            home.app_grid.toggle();
        }
        home.go(3);
        assert!(home
            .system
            .page
            .fields
            .iter()
            .all(|field| field.control == Control::Jump));
        assert!(home.system.locate("files"));
        assert!(home.system.locate("gallery"));
        assert_eq!(home.system.index, 5);
        assert!(home.system.locate("downloads"));
        assert_eq!(home.system.index, 6);
        assert_eq!(home.system.field().unwrap().detail, "添加链接与管理下载");
    }

    #[test]
    fn failed_catalog_freezes_deltas_until_an_authoritative_replay() {
        let mut home = Home::default();
        home.snapshot_failed(true);
        assert!(home.failed());
        let mut game = Game {
            id: "one".into(),
            favorite: true,
            ..Default::default()
        };
        home.install_games(vec![game.clone()]);
        assert!(!home.failed());
        home.snapshot_failed(false);
        assert!(!home.failed());
        home.go(0);
        assert!(home.failed());
        home.go(1);
        home.snapshot_failed(true);
        home.apps_failed = false;
        assert!(home.failed());
        game.state.running = true;
        game.last_played = 100;
        game.task = Some(GameTask {
            kind: GameTaskKind::Uploading,
            percent: Some(93),
            detail: "sync".into(),
        });
        home.update_state(&game.id, game.state);
        home.visit(&game.id, 100);
        home.update_task(game.id.clone(), game.task.clone());
        {
            let previous = home.lib.select().unwrap();
            assert!(
                !previous.state.running && previous.task.is_none() && previous.last_played == 0
            );
        }
        home.install_games(vec![game.clone()]);
        assert!(!home.failed());
        assert_eq!(home.lib.select().as_deref(), Some(&game));
        assert_eq!(home.favorites.select().as_deref(), Some(&game));
    }

    #[test]
    fn cold_replacement_restores_each_views_filtered_position() {
        let mut home = Home::default();
        let mut games: Vec<_> = (0..1000)
            .map(|i| Game {
                id: i.to_string(),
                name: format!("item-{i:04}"),
                favorite: true,
                ..Default::default()
            })
            .collect();
        let finish = |home: &mut Home| {
            let start = Instant::now();
            while home.current().pending {
                home.resolve_search();
                assert!(start.elapsed() < std::time::Duration::from_secs(10));
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        home.install_games(games.clone());
        let mut saved = Vec::new();
        for (tab, index) in [(1, 632), (2, 315)] {
            home.go(tab);
            home.current().resize(960., 426.);
            home.current().conditions("item".into(), 0);
            finish(&mut home);
            let view = home.current();
            view.view.focus(view.grid.len(), index);
            assert!(view.view.scroll > 0.);
            saved.push((tab, view.select().unwrap().id.clone(), view.view.scroll));
        }
        for (i, game) in games.iter_mut().enumerate() {
            if i % 2 == 0 {
                game.developer = "updated".into();
            } else {
                game.aliases = vec!["updated".into()];
            }
        }
        games.reverse();
        home.install_games(games.clone());
        assert!(home.lib.pending && home.favorites.pending);
        assert!(home.lib.select().is_none() && home.favorites.select().is_none());
        home.resolve_search();
        home.install_games(games);
        for (tab, id, scroll) in saved.into_iter().rev() {
            home.go(tab);
            finish(&mut home);
            let view = home.current();
            assert_eq!(view.select().unwrap().id, id);
            assert_eq!(view.view.scroll, scroll);
        }
    }

    #[test]
    fn clearing_or_replacing_a_cold_query_cannot_restore_obsolete_rows() {
        let mut home = Home::default();
        let rows: Vec<_> = (0..1000)
            .map(|n| Game {
                id: n.to_string(),
                name: format!("old-{n}"),
                ..Default::default()
            })
            .collect();
        home.install_games(rows);
        home.lib.conditions("old".into(), 0);
        assert!(home.lib.pending);
        home.resolve_search();
        home.lib.clear_conditions();
        home.resolve_search();
        assert_eq!(home.lib.grid.len(), 1000);
        home.lib.conditions("old".into(), 0);
        home.resolve_search();
        home.install_games(vec![Game {
            id: "0".into(),
            name: "fresh".into(),
            ..Default::default()
        }]);
        home.resolve_search();
        assert!(!home.lib.pending && home.lib.select().is_none());
        home.lib.clear_conditions();
        assert_eq!(home.lib.select().unwrap().name, "fresh");
    }

    #[test]
    fn cold_search_uses_current_names_conditions_and_view_only() {
        let mut home = Home::default();
        let mut games: Vec<_> = (0..1000)
            .map(|i| Game {
                id: i.to_string(),
                name: format!("item-{i}"),
                ..Default::default()
            })
            .collect();
        games[999].favorite = true;
        games[999].name = "雾港来信".into();
        games[999].makers = vec![Maker {
            name: "制作组".into(),
            aliases: vec!["ほしぞら".into()],
            ..Default::default()
        }];
        games[999].aliases = vec!["Mist Port".into()];
        home.install_games(games.clone());
        home.lib.conditions("missing".into(), 0);
        assert!(home.lib.pending && home.lib.select().is_none());
        home.resolve_search();
        home.lib.conditions("wglx".into(), 0);
        home.go(2);
        home.favorites.conditions("hoshizora".into(), 0);
        let start = Instant::now();
        while home.current().pending {
            home.resolve_search();
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(home.favorites.select().unwrap().id, "999");
        home.go(1);
        home.resolve_search();
        assert_eq!(home.lib.select().unwrap().id, "999");
        home.lib.conditions("mistport".into(), 0);
        let index = home.lib.games.borrow().search[999].clone();
        games.reverse();
        games[0].art.cover = "new-cover".into();
        games[0].makers[0].id = "new-credit-id".into();
        games[0].favorite = false;
        home.install_games(games.clone());
        assert!(std::sync::Arc::ptr_eq(
            &index,
            &home.lib.games.borrow().search[0]
        ));
        assert_eq!(home.lib.select().unwrap().id, "999");
        games[0].aliases.clear();
        home.install_games(games);
        assert!(!std::sync::Arc::ptr_eq(
            &index,
            &home.lib.games.borrow().search[0]
        ));
        assert!(home.lib.select().is_none() && home.favorites.select().is_none());
        home.lib.clear_conditions();
        assert_eq!(home.lib.grid.len(), 1000);
    }

    #[test]
    fn task_deltas_do_not_reorder_or_interrupt_the_libraries() {
        let mut home = Home::default();
        let games = (0..1024)
            .map(|i| Game {
                id: i.to_string(),
                name: format!("item-{i:04}"),
                added: 1024 - i,
                favorite: true,
                available: true,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        home.install_games(games);
        home.lib.dragged = true;
        home.lib.shift = 2.25;
        let grid = home.lib.grid.as_ptr();
        let featured = home.lib.featured.as_ptr();
        let task = |kind, percent| {
            Some(GameTask {
                kind,
                percent,
                detail: "同步".into(),
            })
        };
        for n in 0..=100 {
            home.update_task("0".into(), task(GameTaskKind::Syncing, Some(n)));
        }
        assert_eq!(home.lib.grid.as_ptr(), grid);
        assert_eq!(home.lib.featured.as_ptr(), featured);
        assert!(home.lib.dragged && home.lib.shift == 2.25);
        assert_eq!(
            home.lib.select().unwrap().task.as_ref().unwrap().percent,
            Some(100)
        );
        assert_eq!(
            home.lib.select().as_deref(),
            home.favorites.select().as_deref()
        );
        assert_eq!(home.task_rows.len(), 1);
        assert!(prefetchable(&home.lib.select().unwrap()));
        home.update_task("0".into(), task(GameTaskKind::Conflict, None));
        assert_eq!(home.lib.select().unwrap().action(), "选择进度");
        for state in [
            GameState {
                starting: true,
                ..Default::default()
            },
            GameState {
                running: true,
                ..Default::default()
            },
            GameState {
                running: true,
                paused: true,
                ..Default::default()
            },
        ] {
            home.lib.set_state("0", state);
            let g = home.lib.select().unwrap();
            assert_ne!(g.action(), "选择进度");
            assert_eq!(g.primary_action(), GameAction::Play);
            assert!(!prefetchable(&g));
        }
        home.update_task("0".into(), None);
        assert!(home.task_rows.is_empty());
        assert!(!prefetchable(&home.favorites.select().unwrap()));
    }

    #[test]
    fn import_promotion_requires_a_new_library_and_preserves_the_installation() {
        let mut home = Home::default();
        let importing = Game {
            id: "new".into(),
            name: "A".into(),
            added: 42,
            task: Some(GameTask {
                kind: GameTaskKind::Importing,
                percent: Some(56),
                detail: "复制中".into(),
            }),
            ..Default::default()
        };
        let other = Game {
            id: "other".into(),
            name: "B".into(),
            added: 27,
            ..Default::default()
        };
        let games = vec![importing.clone(), other.clone()];
        home.install_games(games);
        home.update_task("new".into(), None);
        let game = home.lib.select().unwrap();
        assert!(game.importing());
        assert_eq!(game.primary_action(), GameAction::ImportTask);
        assert_eq!(play_navigation(&game), Some(Navigation::Jump));
        assert!(!prefetchable(&game));
        drop(game);
        home.lib.nav(Nav::Up);
        home.lib.nav(Nav::Right);
        assert_eq!(home.lib.hero_action(), Some(HeroAction::Play));
        home.install_games(vec![
            other,
            Game {
                task: None,
                available: true,
                ..importing
            },
        ]);
        assert_eq!(home.lib.select().unwrap().id, "new");
        assert_eq!(
            home.lib.select().unwrap().primary_action(),
            GameAction::Play
        );
        home.update_task(
            "new".into(),
            Some(GameTask {
                kind: GameTaskKind::ImportFailed,
                percent: None,
                detail: "失败".into(),
            }),
        );
        assert!(!home.lib.select().unwrap().importing());
        let missing = Game {
            runner: Runner::Native,
            ..Default::default()
        };
        assert_eq!(missing.primary_action(), GameAction::Details);
        assert_eq!(missing.action(), "安装管理");
    }

    #[test]
    fn shared_program_accepts_only_its_registered_roles() {
        for &role in Role::ALL {
            assert_eq!(
                application(role).is_ok(),
                role.program() == Role::Home.program()
            );
        }
    }

    #[test]
    fn detail_command_cannot_turn_into_a_launch_when_the_scan_finishes() {
        let mut g = Game {
            runner: Runner::Steam,
            ..Default::default()
        };
        assert_eq!(g.action(), "安装管理");
        assert_eq!(play_navigation(&g), Some(Navigation::Jump));
        let command = g.primary_action();
        g.available = true;
        assert_eq!(command, GameAction::Details);
        assert_eq!(g.primary_action(), GameAction::Play);
        assert_eq!(play_navigation(&g), None);
        g.state.running = true;
        g.available = false;
        assert_eq!(g.action(), "切回");
        assert_eq!(g.primary_action(), GameAction::Play);
    }

    #[test]
    fn runner_action_is_bound_to_the_displayed_state_and_running_windows_have_priority() {
        let mut game = Game {
            runner: Runner::Emulated(PlatformId::Switch2),
            available: true,
            ..Default::default()
        };
        assert_eq!(game.primary_action(), GameAction::Details);
        for state in [
            RunnerReadiness::Install,
            RunnerReadiness::Busy,
            RunnerReadiness::Prepare,
            RunnerReadiness::Unavailable,
            RunnerReadiness::Unsupported,
        ] {
            game.readiness = Some(state);
            assert_eq!(game.action(), state.label());
            assert_eq!(play_navigation(&game), Some(Navigation::Jump));
            let command = game.primary_action();
            game.readiness = Some(RunnerReadiness::Ready);
            assert_eq!(command, GameAction::Runner(state));
            assert_ne!(command, game.primary_action());
            assert_eq!(game.primary_action(), GameAction::Play);
        }
        game.readiness = Some(RunnerReadiness::Install);
        game.available = false;
        assert_eq!(game.primary_action(), GameAction::Details);
        game.state.running = true;
        assert_eq!(game.action(), "切回");
        game.state.paused = true;
        assert_eq!(game.action(), "唤醒");
        assert_eq!(play_navigation(&game), None);
        assert_eq!(game.primary_action(), GameAction::Play);
    }

    #[test]
    fn a_pending_steam_game_stays_selectable_when_the_catalog_changes() {
        let mut game = Game {
            runner: Runner::Steam,
            state: GameState {
                starting: true,
                ..Default::default()
            },
            ..Default::default()
        };
        for running in [false, true] {
            game.state.running = running;
            assert_eq!(game.action(), "正在启动…");
            assert_eq!(game.primary_action(), GameAction::Play);
        }
        game.state.starting = false;
        assert_eq!(game.action(), "切回");
    }

    #[test]
    fn library_and_favorites_restore_their_own_navigation_state() {
        let mut home = Home::default();
        let games = (0..60)
            .map(|index| Game {
                id: index.to_string(),
                name: format!("Game {index:02}"),
                favorite: true,
                last_played: if index == 0 { 10 } else { 0 },
                ..Default::default()
            })
            .collect::<Vec<_>>();
        home.install_games(games);
        home.lib.resize(960., 426.);
        home.favorites.resize(960., 426.);
        assert!(home.lib.top);

        home.go(2);
        for _ in 0..5 {
            home.current().nav(Nav::Down);
        }
        let id = home.current().select().unwrap().id.clone();
        let scroll = home.favorites.view.scroll;
        assert!(scroll > 0.);
        assert!(!home.favorites.top);

        home.go(1);
        assert!(home.lib.top);
        assert_eq!(home.lib.select().unwrap().id, "0");
        home.go(2);
        assert_eq!(home.current().select().unwrap().id, id);
        assert_eq!(home.favorites.view.scroll, scroll);
        home.current().conditions("missing".into(), 2);
        assert!(home.favorites.select().is_none());
        home.go(1);
        home.current().conditions("Game 04".into(), 0);
        home.go(2);
        assert!(home.go_back());
        assert_eq!(home.tab, 2);
        assert_eq!(home.current().select().unwrap().id, id);
        assert_eq!(home.favorites.view.scroll, scroll);
        assert!(home.go_back());
        assert_eq!(home.tab, 1);
        assert_eq!(home.lib.query, "Game 04");
        assert_eq!(home.current().select().unwrap().id, "4");
        assert!(home.go_back());
        assert!(home.lib.top);
        assert_eq!(home.current().select().unwrap().id, "0");
    }
}
