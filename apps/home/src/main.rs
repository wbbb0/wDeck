mod applications;
mod library;
use applications::{AppGrid, CELL_WIDTH, HEADING_HEIGHT, ROW_HEIGHT};
use library::{can_stop, Gesture, HeroAction, Library, FILTERS, SORTS};
use std::time::Instant;
use wdeck_protocol::*;
use wdeck_ui::slint::{Model, SharedString};
use wdeck_ui::{
    hints, operation_hints, scroll::Surface, sync_rows, Action, Context, Cover, Line,
    OperationHint, Panel, Size,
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

/// Tiles are drawn and hit-tested by absolute index. Keep overlapping
/// items in the same repeater slots on a scroll of a fixed-size window.
/// Collect in logical order first so image requests retain their priority.
fn grid_slots<T>(window: std::ops::Range<usize>, item: impl FnMut(usize) -> T) -> Vec<T> {
    let start = window.start;
    let mut slots: Vec<_> = window.map(item).collect();
    let len = slots.len();
    if len != 0 {
        slots.rotate_right(start % len);
    }
    slots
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
    favorites: Library,
    apps: Vec<Application>,
    blurred_apps: Vec<String>,
    tab: usize,
    system: Panel,
    app_grid: AppGrid,
    all: bool,
    pending: String,
    layout: String,
    maker_choices: Vec<(String, String)>,
}
impl Default for Home {
    fn default() -> Self {
        prepare_search();
        let system = Panel::new(
            Page::new("system", "系统").style(Style::Tiles).fields([
                Field::new("layouts", "按键布局管理")
                    .note("默认布局、游戏绑定与按键测试")
                    .glyph("gamepad"),
                Field::new("updates", "更新")
                    .note("Armada、Steam 与运行器")
                    .glyph("update"),
                Field::new("files", "文件管理")
                    .note("本地文件、移动设备与网络存储")
                    .glyph("folder"),
                Field::new("system", "系统设置")
                    .note("网络、显示、声音与电源")
                    .glyph("settings"),
                Field::new("disk", "存储管理")
                    .note("卷容量、游戏与存档占用")
                    .glyph("storage"),
            ]),
        );
        let mut favorites = Library::default();
        favorites.favorite = true;
        Self {
            lib: Library::default(),
            favorites,
            apps: vec![],
            blurred_apps: vec![],
            tab: 1,
            system,
            app_grid: AppGrid::default(),
            all: false,
            pending: String::new(),
            layout: String::new(),
            maker_choices: Vec::new(),
        }
    }
}
impl Home {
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
        if self.tab == 0 {
            self.applications();
        }
    }
    fn applications(&mut self) -> bool {
        self.app_grid.replace(&self.apps, self.all)
    }
    fn library_menu(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        self.layout = "library".into();
        c.show(
            Page::new("library", "游戏库").style(Style::Dialog).fields([
                Field::new("add", "添加游戏").glyph("add").action(),
                Field::new("sort", "排序").glyph("sort"),
                Field::new("filter", "筛选").glyph("filter"),
                Field::new("search", "搜索游戏").glyph("search").action(),
                Field::new("clear", "清除搜索与筛选")
                    .glyph("all")
                    .action()
                    .off(!self.current().filtered()),
                Field::new("hidden", "已隐藏的游戏").glyph("hidden"),
                Field::new("storage", "存储与游戏库").glyph("storage"),
                Field::new("steam-list", "Steam 游戏清单").glyph("steam"),
            ]),
        );
    }
    fn options(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        let Some(g) = l.select().cloned() else {
            return;
        };
        let stoppable = can_stop(&g);
        self.pending = g.id;
        self.layout = "game".into();
        let mut menu = Page::new("game", g.name).style(Style::Dialog).fields([
            Field::new(
                "favorite",
                if g.favorite {
                    "取消收藏"
                } else {
                    "加入收藏"
                },
            )
            .glyph(if g.favorite { "unfavorite" } else { "favorite" })
            .action(),
            Field::new("details", "查看详情").glyph("details"),
            Field::new("metadata", "编辑元数据").glyph("edit"),
            Field::new("profile", "选择输入布局").glyph("gamepad"),
            Field::new("settings", "游戏设置").glyph("settings"),
        ]);
        if !g.state.running
            && g.available
            && g.runner.platform().is_some()
            && g.readiness == Some(RunnerReadiness::Prepare)
        {
            menu.push(Field::new("prepare", "提前准备").glyph("download").action());
        }
        if g.outside_library && g.runner != Runner::Steam {
            menu.push(
                Field::new("relocate", "移动到库")
                    .glyph("move")
                    .off(g.state.running),
            );
        }
        if stoppable {
            menu.push(Field::new("stop", "停止游戏").action());
        }
        menu.push(
            Field::new("remove", "隐藏游戏")
                .glyph("hidden")
                .action()
                .off(g.state.running),
        );
        c.show(menu);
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
                Field::new("category", "游戏类型").value(if lib.category.is_empty() {
                    "全部类型"
                } else {
                    category_name(&lib.category)
                }),
            );
            p.push(
                Field::new("maker", "制作组")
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
                    l.reconcile(None);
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
            "game" => {
                if key == "stop" {
                    let id = self.pending.clone();
                    let game = self.current().games.iter().find(|g| g.id == id);
                    if game.is_some_and(can_stop) {
                        c.send(Command::Game {
                            id,
                            action: GameAction::Stop,
                        });
                    }
                    return;
                }
                let action = match key {
                    "settings" => GameAction::Settings,
                    "prepare" => GameAction::Prepare,
                    "details" => GameAction::Details,
                    "metadata" => GameAction::Metadata,
                    "relocate" => GameAction::Relocate,
                    "profile" => GameAction::Profile,
                    "remove" => GameAction::Remove,
                    "favorite" => GameAction::Favorite,
                    _ => return,
                };
                c.send(Command::Game {
                    id: self.pending.clone(),
                    action,
                });
            }
            "app" if key == "blur" => {
                if let Ok(blurred) = value.parse() {
                    c.send(Command::PreviewBlur {
                        id: self.pending.clone(),
                        blurred,
                    });
                }
            }
            "app" if key == "pin" => c.send(Command::Application {
                id: self.pending.clone(),
                pin: true,
            }),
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
        if l.library_entry() {
            l.open_grid();
        } else if let Some(g) = l.select() {
            let command = Command::Game {
                id: g.id.clone(),
                action: g.primary_action(),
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
                let mut page = Page::new("app", &tile.title).style(Style::Dialog);
                if let Some(app) = self.apps.iter().find(|a| a.id == key) {
                    page.push(
                        Field::new(
                            "pin",
                            if app.pinned {
                                "取消固定"
                            } else {
                                "固定到常用应用"
                            },
                        )
                        .action(),
                    );
                }
                page.push(
                    Field::new("blur", "模糊后台预览")
                        .toggle(self.blurred_apps.iter().any(|id| id == key)),
                );
                c.show(page);
            } else if key == ":files" {
                self.draw_apps(c);
                c.send(Command::Open(Route::Files(None)));
            } else if key == ":steam" {
                self.draw_apps(c);
                c.send(Command::Open(Route::Steam));
            } else {
                let command = Command::Application {
                    id: key.into(),
                    pin: false,
                };
                self.draw_apps(c);
                c.send(command);
            }
        } else if self.tab == 3 {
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
                    self.all = !self.all;
                    if self.all {
                        c.send(Command::Refresh);
                    }
                    self.applications();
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
            _ => self.current().nav(n),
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
        if n == 2 {
            w.set_favorite_count(l.grid.len() as i32);
            w.set_favorite_columns(l.columns as i32);
            w.set_favorite_current(l.index as i32);
            w.set_favorite_dragging(l.dragged);
            w.set_favorite_focus_direct(l.direct);
            w.set_favorite_scroll(l.scroll);
            w.set_favorite_sort(SORTS[l.sort].into());
            w.set_favorite_filter(filter.into());
            w.set_favorite_condition(l.filtered());
            w.set_favorite_query(l.query.as_str().into());
        } else {
            w.set_count(l.grid.len() as i32);
            w.set_columns(l.columns as i32);
            w.set_featured_index(l.featured_index as i32);
            w.set_current(l.index as i32);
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
            w.set_scroll(l.scroll);
            w.set_shift(l.shift);
            w.set_sort(SORTS[l.sort].into());
            w.set_filter(filter.into());
            w.set_condition(l.filtered());
            w.set_query(l.query.as_str().into());
        }
        if n != 2 {
            let featured = l.featured.get(l.featured_index).map(|&i| &l.games[i]);
            w.set_hero_game_id(featured.map_or("", |g| g.id.as_str()).into());
            if let Some(g) = featured {
                w.set_name(g.name.as_str().into());
                w.set_play(g.action().into());
                w.set_game_paused(g.state.paused);
                w.set_game_stoppable(can_stop(g));
                w.set_info(if g.developer.is_empty() {
                    SharedString::from(g.origin())
                } else {
                    format!("{}   ·   {}", g.developer, g.origin()).into()
                });
                w.set_game_icon(c.image(&g.art.icon, Size::Icon));
                let (logo, shade) = c.game_logo(g);
                w.set_logo_shade(shade);
                w.set_game_logo(logo);
            } else {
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
            let grid = l.grid.get(l.index).map(|&i| &l.games[i]);
            update_backdrop(c, &w, grid.map_or(&blank, |g| &g.art), true);
        }
        let mut tile = |index, idx: usize| {
            let game = &l.games[idx];
            Cover {
                index,
                id: game.id.as_str().into(),
                title: game.name.as_str().into(),
                detail: game.origin().into(),
                platform: game.runner.platform().map_or("", PlatformId::label).into(),
                icon: if game.art.cover.is_empty() && !game.art.icon.is_empty() {
                    c.image(&game.art.icon, Size::Icon)
                } else {
                    Default::default()
                },
                pix: c.image(&game.art.cover, Size::Cover),
                favorite: game.favorite,
                running: game.state.running,
                starting: game.state.starting,
                paused: game.state.paused,
            }
        };
        if n != 2 {
            sync_rows(
                w.get_featured(),
                l.featured_window()
                    .map(|i| {
                        l.featured.get(i).map_or_else(
                            || Cover {
                                index: i as i32,
                                title: "游戏库".into(),
                                detail: format!("{} 款游戏", l.grid.len()).into(),
                                ..Default::default()
                            },
                            |&idx| tile(i as i32, idx),
                        )
                    })
                    .collect(),
                |rows| w.set_featured(rows),
            );
        }
        let window = l.window();
        w.set_library_grid_first(window.start as i32);
        let rows = grid_slots(window, |i| tile(i as i32, l.grid[i]));
        if n == 2 {
            sync_rows(w.get_favorite_grid(), rows, |rows| {
                w.set_favorite_grid(rows)
            });
        } else {
            sync_rows(w.get_grid(), rows, |rows| w.set_grid(rows));
        }
        operation_hints(
            &w,
            [
                OperationHint::new(Nav::Lt, "接下来玩").visible(!l.featured.is_empty() && !l.top),
                OperationHint::new(Nav::B, "清除条件").visible(l.filtered() && !l.grid.is_empty()),
                OperationHint::new(Nav::X, "游戏库菜单"),
                OperationHint::new(Nav::Y, "游戏菜单").visible(l.select().is_some() && !l.top),
                OperationHint::new(Nav::Select, "停止游戏")
                    .visible(!l.top && l.select().is_some_and(can_stop)),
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
            if self.all {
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
        sync_rows(
            w.get_application_items(),
            window
                .map(|i| {
                    let tile = &self.app_grid.tiles[i];
                    Line {
                        id: tile.id.as_str().into(),
                        title: tile.title.as_str().into(),
                        icon: tile.glyph.into(),
                        pix: c.image(&tile.icon, Size::Icon),
                        ..Default::default()
                    }
                })
                .collect(),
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
                Event::Library { .. } | Event::GameState { .. } | Event::GameVisited { .. }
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
            }) => {
                c.sync_logo_assets(&games);
                let library_interrupted = self.lib.reconcile(Some(games.clone()));
                let favorites_interrupted = self.favorites.reconcile(Some(games));
                self.apps = apps;
                self.blurred_apps = blurred_apps;
                let applications_changed = self.applications();
                match self.tab {
                    0 if applications_changed => c.cancel_scroll(Surface::Applications),
                    1 if library_interrupted => {
                        c.cancel_scroll(Surface::LibraryGrid);
                        c.cancel_scroll(Surface::LibraryFeatured);
                    }
                    2 if favorites_interrupted => c.cancel_scroll(Surface::LibraryGrid),
                    _ => {}
                }
            }
            Action::Receive(Event::GameState { id, state }) => {
                self.lib.set_state(&id, state);
                self.favorites.set_state(&id, state);
            }
            Action::Receive(Event::GameVisited { id, at }) => {
                let library_interrupted = self.lib.visit(&id, at);
                let favorites_interrupted = self.favorites.visit(&id, at);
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
                self.current().cancel();
            }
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
                    self.current().wheel(x, y);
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
        match self.tab {
            0 => {
                self.draw_apps(c);
                hints(
                    &w,
                    &[
                        (
                            Nav::X,
                            if self.all {
                                "常用应用"
                            } else {
                                "所有应用"
                            },
                        ),
                        (Nav::Y, "管理"),
                    ],
                );
            }
            3 => {
                w.set_data(c.render_panel(&mut self.system, true));
                hints(&w, &[(Nav::X, "电源")]);
            }
            _ => self.draw_library(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn grid_reuses_overlap_without_reusing_the_wrong_cover() {
        use std::ops::Range;
        // One of seven visible rows changes. Reversing keeps the same six.
        let render = |range: Range<usize>| grid_slots(range, |i| i);
        let a = render(21..70);
        let b = render(28..77);
        assert_eq!(a.iter().zip(&b).filter(|(a, b)| a != b).count(), 7);
        assert_eq!(render(21..70), a);

        for range in [0..0, 0..21, 4..24, 7..56, 14..70, 21..70, 98..101, 98..99] {
            let expected: Vec<_> = range.clone().collect();
            let mut got = render(range.clone());
            for (slot, i) in got.iter().enumerate() {
                assert_eq!(*i % got.len(), slot);
            }
            got.sort_unstable();
            assert_eq!(got, expected);

            // The slot is only a position. Reordering, filtering or an
            // asynchronously decoded cover still supplies the new payload.
            let updated = grid_slots(range, |i| (i, 101 - i, true));
            for (index, value, loaded) in updated {
                assert_eq!(value, 101 - index);
                assert!(loaded);
            }
        }
    }

    #[test]
    fn detail_command_cannot_turn_into_a_launch_when_the_scan_finishes() {
        let mut g = Game {
            runner: Runner::Steam,
            ..Default::default()
        };
        assert_eq!(g.action(), "查看详情");
        let command = g.primary_action();
        g.available = true;
        assert_eq!(command, GameAction::Details);
        assert_eq!(g.primary_action(), GameAction::Play);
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
        home.lib.reconcile(Some(games.clone()));
        home.favorites.reconcile(Some(games));
        home.lib.resize(960., 426.);
        home.favorites.resize(960., 426.);
        assert!(home.lib.top);

        home.go(2);
        for _ in 0..5 {
            home.current().nav(Nav::Down);
        }
        let id = home.current().select().unwrap().id.clone();
        let scroll = home.favorites.scroll;
        assert!(scroll > 0.);
        assert!(!home.favorites.top);

        home.go(1);
        assert!(home.lib.top);
        assert_eq!(home.lib.select().unwrap().id, "0");
        home.go(2);
        assert_eq!(home.current().select().unwrap().id, id);
        assert_eq!(home.favorites.scroll, scroll);
        home.current().conditions("missing".into(), 2);
        assert!(home.favorites.select().is_none());
        home.go(1);
        home.current().conditions("Game 04".into(), 0);
        home.go(2);
        assert!(home.go_back());
        assert_eq!(home.tab, 2);
        assert_eq!(home.current().select().unwrap().id, id);
        assert_eq!(home.favorites.scroll, scroll);
        assert!(home.go_back());
        assert_eq!(home.tab, 1);
        assert_eq!(home.lib.query, "Game 04");
        assert_eq!(home.current().select().unwrap().id, "4");
        assert!(home.go_back());
        assert!(home.lib.top);
        assert_eq!(home.current().select().unwrap().id, "0");
    }
}
