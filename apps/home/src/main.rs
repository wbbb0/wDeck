mod applications;
mod library;
use applications::{AppGrid, CELL_WIDTH, HEADING_HEIGHT, ROW_HEIGHT};
use library::{HeroAction, Library, FILTERS, SORTS};
use wdeck_protocol::*;
use wdeck_ui::slint::{Model, SharedString};
use wdeck_ui::{hints, sync_rows, Action, Context, Cover, Line, Panel, Size};

fn main() -> anyhow::Result<()> {
    wdeck_ui::run(Role::Home, Home::default())
}

struct Home {
    lib: Library,
    favorites: Library,
    apps: Vec<Application>,
    tab: usize,
    system: Panel,
    app_grid: AppGrid,
    all: bool,
    pending: String,
    layout: String,
}
impl Default for Home {
    fn default() -> Self {
        let system = Panel::new(
            Page::new("system", "系统").style(Style::Tiles).fields([
                Field::new("layouts", "按键布局管理")
                    .note("默认布局、游戏绑定与按键测试")
                    .glyph("gamepad"),
                Field::new("updates", "更新")
                    .note("Armada、驱动与运行器")
                    .glyph("update"),
                Field::new("files", "文件管理")
                    .note("本地文件、移动设备与网络存储")
                    .glyph("folder"),
                Field::new("system", "系统设置")
                    .note("网络、显示、声音与电源")
                    .glyph("settings"),
            ]),
        );
        let mut favorites = Library::default();
        favorites.favorite = true;
        Self {
            lib: Library::default(),
            favorites,
            apps: vec![],
            tab: 1,
            system,
            app_grid: AppGrid::default(),
            all: false,
            pending: String::new(),
            layout: String::new(),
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
        if self.tab == 0 {
            self.applications();
        }
    }
    fn applications(&mut self) {
        self.app_grid.replace(&self.apps, self.all);
    }
    fn library_menu(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        self.layout = "library".into();
        c.show(Page::new("library", "游戏库").style(Style::Dialog).fields([
            Field::new("add", "添加游戏").glyph("add").action(),
            Field::new("sort", "排序").glyph("sort"),
            Field::new("filter", "筛选").glyph("filter"),
            Field::new("search", "搜索游戏").glyph("search").action(),
            Field::new("all", "显示全部游戏").glyph("all").action(),
            Field::new("hidden", "已隐藏的游戏").glyph("hidden"),
            Field::new("storage", "存储与游戏库").glyph("storage"),
        ]));
    }
    fn options(&mut self, c: &mut Context) {
        let l = self.current();
        l.cancel();
        let Some(g) = l.select().cloned() else {
            return;
        };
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
        if g.outside_library && g.runner != Runner::Steam {
            menu.push(
                Field::new("relocate", "移动到库")
                    .glyph("move")
                    .off(g.running),
            );
        }
        menu.push(
            Field::new(
                "remove",
                if g.runner == Runner::Steam {
                    "隐藏游戏"
                } else {
                    "移出游戏库"
                },
            )
            .glyph(if g.runner == Runner::Steam {
                "hidden"
            } else {
                "remove"
            })
            .action()
            .off(g.running),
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
        c.show(p);
    }
    fn changed(&mut self, c: &mut Context, key: &str, value: String) {
        if key == "query" {
            let l = self.current();
            l.query = value;
            l.top = false;
            l.index = 0;
            l.reconcile(None);
            return;
        }
        match self.layout.as_str() {
            "sort" | "filter" => {
                let sort = self.layout == "sort";
                let l = self.current();
                let index = key.parse::<usize>().unwrap_or(0).min(3);
                if sort {
                    l.sort = index;
                } else {
                    l.filter = index;
                }
                l.reconcile(None);
                l.top = false;
                l.reveal();
            }
            "library" => match key {
                "add" => c.send(Command::Open(Route::Add)),
                "search" => self.search(c),
                "sort" => self.choose(c, true),
                "filter" => self.choose(c, false),
                "hidden" => c.send(Command::Open(Route::Hidden)),
                "all" => {
                    self.go(1);
                    let l = self.current();
                    l.filter = 0;
                    l.query.clear();
                    l.top = false;
                    l.index = 0;
                    l.scroll = 0.;
                    l.reconcile(None);
                }
                "storage" => c.send(Command::Open(Route::Storage)),
                _ => {}
            },
            "game" => {
                let action = match key {
                    "settings" => GameAction::Settings,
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
        if let Some(g) = l.select() {
            c.send(Command::Game {
                id: g.id.clone(),
                action: GameAction::Play,
            });
        } else if self.tab == 2 {
            self.go(1)
        } else {
            c.send(Command::Open(Route::Add));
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
                let Some(app) = self.apps.iter().find(|a| a.id == key) else {
                    return;
                };
                self.layout = "app".into();
                self.pending = key.into();
                c.show(
                    Page::new("app", &app.title)
                        .style(Style::Dialog)
                        .fields([Field::new(
                            "pin",
                            if app.pinned {
                                "取消固定"
                            } else {
                                "固定到常用应用"
                            },
                        )
                        .action()]),
                );
            } else if key == ":files" {
                c.send(Command::Open(Route::Files(None)));
            } else if key == ":steam" {
                c.send(Command::Open(Route::Steam));
            } else {
                c.send(Command::Application {
                    id: key.into(),
                    pin: false,
                });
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
                _ => return,
            }));
        }
    }
    fn nav(&mut self, c: &mut Context, n: Nav) {
        match n {
            Nav::Lb => self.go(self.tab.saturating_sub(1)),
            Nav::Rb => self.go(self.tab + 1),
            Nav::B if self.tab == 1 && self.lib.hero_action().is_some() => self.lib.nav(n),
            Nav::B => {
                if self.tab != 1 {
                    self.go(1)
                } else if !self.lib.query.is_empty() || self.lib.filter != 0 {
                    self.lib.filter = 0;
                    self.lib.query.clear();
                    self.lib.reconcile(None);
                } else if !self.lib.top && !self.lib.recent.is_empty() {
                    self.lib.nav(Nav::Lt);
                } else {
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
            Nav::A => self.launch(c),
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
        let filter = if l.query.is_empty() {
            FILTERS[l.filter]
        } else {
            "搜索结果"
        };
        if n == 2 {
            w.set_favorite_count(l.grid.len() as i32);
            w.set_favorite_columns(l.columns as i32);
            w.set_favorite_current(l.index as i32);
            w.set_favorite_dragging(l.dragged);
            w.set_favorite_scroll(l.scroll);
            w.set_favorite_sort(SORTS[l.sort].into());
            w.set_favorite_filter(filter.into());
        } else {
            w.set_count(l.grid.len() as i32);
            w.set_columns(l.columns as i32);
            w.set_last(l.history as i32);
            w.set_current(l.index as i32);
            w.set_top(l.top);
            w.set_hero_focus(
                match l.hero_action() {
                    Some(HeroAction::Play) => "play",
                    Some(HeroAction::Options) => "options",
                    None => "",
                }
                .into(),
            );
            w.set_have_recent(!l.recent.is_empty());
            w.set_dragging(l.dragged);
            w.set_displacement(l.snap);
            w.set_scroll(l.scroll);
            w.set_shift(l.shift);
            w.set_sort(SORTS[l.sort].into());
            w.set_filter(filter.into());
        }
        if let Some(i) = l.recent.get(l.history) {
            let g = &l.games[*i];
            w.set_name(g.name.as_str().into());
            w.set_play(g.action().into());
            w.set_info(if g.developer.is_empty() {
                SharedString::from(g.origin())
            } else {
                format!("{}   ·   {}", g.developer, g.origin()).into()
            });
            w.set_game_icon(c.image(&g.art.icon, Size::Icon));
            if let Some(img) = c.backdrop(&g.art) {
                let visible = if w.get_blend() {
                    w.get_hero()
                } else {
                    w.get_previous()
                };
                if visible != img {
                    let next = !w.get_blend();
                    if next {
                        w.set_hero(img);
                    } else {
                        w.set_previous(img);
                    }
                    w.set_blend(next);
                }
            }
            if l.top {
                // One neighbor on either side, within the existing LRU budget.
                for pos in [l.history.checked_sub(1), Some(l.history + 1)]
                    .into_iter()
                    .flatten()
                {
                    if let Some(&j) = l.recent.get(pos) {
                        let _ = c.backdrop(&l.games[j].art);
                    }
                }
            }
        }
        let mut tile = |index, idx: usize| {
            let game = &l.games[idx];
            Cover {
                index,
                title: game.name.as_str().into(),
                detail: game.origin().into(),
                pix: c.image(&game.art.cover, Size::Cover),
                favorite: game.favorite,
                running: game.running,
            }
        };
        if n != 2 {
            sync_rows(
                w.get_recent(),
                l.recent_window()
                    .map(|i| tile(i as i32, l.recent[i]))
                    .collect(),
                |rows| w.set_recent(rows),
            );
        }
        let rows = l.window().map(|i| tile(i as i32, l.grid[i])).collect();
        if n == 2 {
            sync_rows(w.get_favorite_grid(), rows, |rows| {
                w.set_favorite_grid(rows)
            });
        } else {
            sync_rows(w.get_grid(), rows, |rows| w.set_grid(rows));
        }
        let mut labels = vec![(Nav::Lb, if n == 2 { "游戏库" } else { "应用" })];
        if !l.recent.is_empty() {
            labels.push(if l.hero_action().is_some() {
                (Nav::Down, "最近游玩")
            } else if l.top {
                (Nav::Down, "全部游戏")
            } else {
                (Nav::Lt, "回到最近")
            });
        }
        labels.push((
            Nav::A,
            l.select()
                .map_or(if n == 2 { "游戏库" } else { "添加游戏" }, |g| {
                    if l.hero_action() == Some(HeroAction::Options) {
                        "更多操作"
                    } else if g.running {
                        "切回"
                    } else {
                        "启动"
                    }
                }),
        ));
        labels.push((Nav::X, "游戏库菜单"));
        if !l.grid.is_empty() {
            labels.push((Nav::Y, "游戏菜单"));
        }
        labels.push((Nav::Rb, if n == 2 { "系统" } else { "收藏" }));
        hints(&w, &labels);
    }

    fn draw_apps(&mut self, c: &mut Context) {
        let (width, height) = c.dimensions();
        self.app_grid.resize(width, height);
        let w = c.w.clone_strong();
        w.set_application_ease(
            w.get_application_columns() == self.app_grid.columns as i32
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
    fn handle(&mut self, c: &mut Context, ev: Action) {
        match ev {
            Action::Receive(Event::Library { games, apps }) => {
                self.lib.reconcile(Some(games.clone()));
                self.favorites.reconcile(Some(games));
                self.apps = apps;
                self.applications();
            }
            Action::Receive(Event::Tabs { tab }) => self.go(tab as usize),
            Action::Receive(Event::Activation { active: false, .. }) => {
                self.current().cancel();
            }
            Action::Nav(n) => self.nav(c, n),
            Action::Change(key, value) => self.changed(c, &key, value),
            Action::Tab(i) => self.go(i),
            Action::Click(id) => self.tile(c, Some(&id), false),
            Action::Context(id) => self.tile(c, Some(&id), true),
            Action::Gesture(op, _, y) if self.tab == 0 && op == "apps-drag" => {
                self.app_grid.scroll_by(y);
            }
            Action::Gesture(op, x, y) if matches!(self.tab, 1 | 2) => {
                if let Some(nav) = self.current().gesture(&op, x, y) {
                    self.nav(c, nav);
                }
            }
            Action::Gesture(op, _, dy) if self.tab == 3 && op == "sheet-pan" => {
                self.system.pan(dy, true)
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
                "Add" => c.send(Command::Open(Route::Add)),
                "Filter" => self.choose(c, false),
                "Sort" => self.choose(c, true),
                "Library" => self.go(1),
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
                        (Nav::B, "返回"),
                        (Nav::A, "打开"),
                        (
                            Nav::X,
                            if self.all {
                                "常用应用"
                            } else {
                                "所有应用"
                            },
                        ),
                        (Nav::Y, "管理"),
                        (Nav::Rb, "游戏库"),
                    ],
                );
            }
            3 => {
                w.set_data(c.render_panel(&mut self.system, true));
                hints(
                    &w,
                    &[
                        (Nav::Lb, "收藏"),
                        (Nav::B, "返回"),
                        (Nav::A, "进入"),
                        (Nav::X, "电源"),
                    ],
                );
            }
            _ => self.draw_library(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
