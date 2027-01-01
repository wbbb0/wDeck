use std::{cmp::Reverse, ops::Range};
use wdeck_protocol::{Application, Nav, STEAM_APP_ID};
use wdeck_ui::scroll::Axis;
use wdeck_ui::{slint::Image, Line};

pub const CELL_WIDTH: f32 = 100.;
pub const ROW_HEIGHT: f32 = 92.;
pub const HEADING_HEIGHT: f32 = 49.;

pub fn line(app: &Application, old: Option<&Line>, pix: Image) -> Option<Line> {
    let glyph = if app.id == STEAM_APP_ID {
        "steam"
    } else {
        "file"
    };
    if old.is_some_and(|v| {
        v.id == app.id.as_str() && v.title == app.title.as_str() && v.icon == glyph && v.pix == pix
    }) {
        return None;
    }
    Some(Line {
        id: app.id.as_str().into(),
        title: app.title.as_str().into(),
        icon: glyph.into(),
        pix,
        ..Default::default()
    })
}

pub struct AppGrid {
    apps: Vec<Application>,
    order: Vec<usize>,
    pub all: bool,
    pub columns: usize,
    pub selected: usize,
    pub scroll: f32,
    column: usize,
    height: f32,
}

impl Default for AppGrid {
    fn default() -> Self {
        Self {
            apps: Vec::new(),
            order: Vec::new(),
            all: false,
            columns: 9,
            selected: 0,
            scroll: 0.,
            column: 0,
            height: 426.,
        }
    }
}

impl AppGrid {
    pub fn replace(&mut self, apps: Vec<Application>) -> bool {
        self.project(Some(apps))
    }

    pub fn toggle(&mut self) -> bool {
        self.all = !self.all;
        self.project(None)
    }

    pub fn visit(&mut self, id: &str, at: i64) -> bool {
        let Some(app) = self.apps.iter_mut().find(|app| app.id == id) else {
            return false;
        };
        if at <= app.last_access {
            return false;
        }
        app.last_access = at;
        !self.all && app.frequent && self.project(None)
    }

    fn project(&mut self, update: Option<Vec<Application>>) -> bool {
        let apps = update.as_deref().unwrap_or(&self.apps);
        let mut order: Vec<_> = (0..apps.len())
            .filter(|&i| self.all || apps[i].frequent)
            .collect();
        if !self.all {
            // Stable ties retain Session's name and desktop ID order.
            order.sort_by_key(|&i| Reverse(apps[i].last_access));
        }
        let changed = !self
            .order
            .iter()
            .map(|&i| &self.apps[i].id)
            .eq(order.iter().map(|&i| &apps[i].id));
        if changed {
            self.selected = self
                .tile()
                .and_then(|tile| order.iter().position(|&i| apps[i].id == tile.id))
                .unwrap_or_else(|| self.selected.min(order.len().saturating_sub(1)));
        }
        self.order = order;
        if let Some(apps) = update {
            self.apps = apps;
        }
        if !changed {
            return false;
        }
        self.column = self.selected % self.columns;
        self.reveal();
        true
    }

    pub fn resize(&mut self, width: f32, height: f32) {
        let columns = (width / CELL_WIDTH).floor().clamp(1., 14.) as usize;
        if columns == self.columns && self.height == height {
            return;
        }
        self.columns = columns;
        self.column = self.selected % columns;
        self.height = height;
        self.reveal();
    }

    pub fn at(&self, index: usize) -> &Application {
        &self.apps[self.order[index]]
    }

    pub fn tile(&self) -> Option<&Application> {
        self.order.get(self.selected).map(|&i| &self.apps[i])
    }

    pub fn locate(&mut self, id: &str) -> bool {
        let Some(index) = self.order.iter().position(|&i| self.apps[i].id == id) else {
            return false;
        };
        self.selected = index;
        self.column = index % self.columns;
        self.reveal();
        true
    }

    fn visible_rows(&self) -> f32 {
        ((self.height - HEADING_HEIGHT) / ROW_HEIGHT).max(1.)
    }

    fn rows(&self) -> Axis {
        Axis::new(self.order.len().div_ceil(self.columns), self.visible_rows())
    }
    fn reveal(&mut self) {
        self.scroll = self
            .rows()
            .reveal(self.scroll, self.selected / self.columns);
    }
    pub fn window(&self) -> Range<usize> {
        let rows = self.rows().window(self.scroll, 2);
        rows.start * self.columns..(rows.end * self.columns).min(self.order.len())
    }
    pub fn nav(&mut self, nav: Nav) {
        let Some(last) = self.order.len().checked_sub(1) else {
            return;
        };
        let row = self.selected / self.columns;
        let col = self.selected % self.columns;
        let last_row = last / self.columns;
        match nav {
            Nav::Left if col > 0 => {
                self.selected -= 1;
                self.column = col - 1;
            }
            Nav::Right if col + 1 < self.columns && self.selected < last => {
                self.selected += 1;
                self.column = col + 1;
            }
            Nav::Up if row > 0 => self.select_row(row - 1),
            Nav::Down if row < last_row => self.select_row(row + 1),
            Nav::Lt => {
                self.selected = 0;
                self.column = 0;
            }
            Nav::Rt => self.select_row((row + self.visible_rows() as usize).min(last_row)),
            _ => {}
        }
        self.reveal();
    }

    fn select_row(&mut self, row: usize) {
        self.selected = (row * self.columns + self.column).min(self.order.len().saturating_sub(1));
    }

    pub fn scroll_by(&mut self, pixels: f32) {
        if self.order.is_empty() || pixels == 0. {
            return;
        }
        self.scroll = self.rows().clamp(self.scroll + pixels / ROW_HEIGHT);
        let row = self
            .rows()
            .follow(self.scroll, self.selected / self.columns);
        if row != self.selected / self.columns {
            self.select_row(row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(count: usize) -> Vec<Application> {
        (0..count)
            .map(|index| Application {
                id: format!("app-{index}"),
                title: format!("App {index}"),
                frequent: index % 2 == 0,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn application_tiles_only_reuse_current_identity_title_glyph_and_icon() {
        let mut app = Application {
            id: STEAM_APP_ID.into(),
            title: "Steam".into(),
            ..Default::default()
        };
        let first = line(&app, None, Image::default()).unwrap();
        assert_eq!(first.icon, "steam");
        assert!(line(&app, Some(&first), Image::default()).is_none());
        app.id = "new".into();
        let next = line(&app, Some(&first), Image::default()).unwrap();
        assert_eq!(next.id, "new");
        assert_eq!(next.icon, "file");
        app.title = "标题".into();
        let renamed = line(&app, Some(&next), Image::default()).unwrap();
        assert_eq!(renamed.title, "标题");
        let icon = Image::from_rgb8(wdeck_ui::slint::SharedPixelBuffer::new(2, 2));
        let loaded = line(&app, Some(&renamed), icon.clone()).unwrap();
        assert!(line(&app, Some(&loaded), icon).is_none());
        let evicted = line(&app, Some(&loaded), Image::default()).unwrap();
        assert_eq!(evicted.pix.size().width, 0);
    }

    #[test]
    fn keeps_current_app_by_id_when_items_refresh_or_view_switches() {
        let mut apps = fixture(32);
        apps[2].id = STEAM_APP_ID.into();
        let mut grid = AppGrid::default();
        grid.replace(apps);
        grid.toggle();
        assert!(grid.locate("app-6"));
        grid.toggle();
        assert_eq!(grid.tile().unwrap().id, "app-6");
        assert!(!grid.locate("app-7"));
        assert_eq!(grid.at(1).id, ":steam");
        assert!(grid.locate(":steam"));
        grid.toggle();
        assert_eq!(grid.tile().unwrap().id, ":steam");
    }

    #[test]
    fn frequent_visits_use_session_order_for_ties_and_do_not_move_all_apps() {
        let mut apps = fixture(5);
        for app in &mut apps[..4] {
            app.frequent = true;
        }
        apps[4].frequent = false;
        apps[2].id = STEAM_APP_ID.into();
        apps[2].last_access = 10;
        apps[3].last_access = 10;
        let mut grid = AppGrid::default();
        grid.replace(apps);
        let ids = |grid: &AppGrid| {
            grid.order
                .iter()
                .map(|&i| grid.apps[i].id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&grid), [":steam", "app-3", "app-0", "app-1"]);
        assert!(grid.visit("app-1", 20));
        assert_eq!(grid.tile().unwrap().id, ":steam");
        assert!(!grid.visit("app-1", 9));
        assert!(!grid.visit("gone", 100));
        assert!(!grid.visit("app-4", 21));
        assert_eq!(ids(&grid), ["app-1", ":steam", "app-3", "app-0"]);
        grid.toggle();
        assert!(!grid.visit(":steam", 30));
        assert_eq!(ids(&grid), ["app-0", "app-1", ":steam", "app-3", "app-4"]);
        assert_eq!(grid.at(4).last_access, 21);
        assert_eq!(grid.tile().unwrap().id, ":steam");
        grid.toggle();
        assert_eq!(ids(&grid), [":steam", "app-1", "app-3", "app-0"]);
    }

    #[test]
    fn removing_the_last_frequent_item_clears_the_grid_until_switching_back() {
        let mut apps = fixture(120);
        let mut grid = AppGrid::default();
        grid.replace(apps.clone());
        assert!(grid.locate("app-116"));
        assert!(grid.scroll > 0.);
        apps[116].frequent = false;
        grid.replace(apps.clone());
        assert_eq!(grid.tile().unwrap().id, "app-118");
        apps[118].frequent = false;
        grid.replace(apps.clone());
        assert_eq!(grid.tile().unwrap().id, "app-114");
        for app in &mut apps {
            app.frequent = false;
        }
        grid.replace(apps);
        for nav in [Nav::Down, Nav::Up, Nav::Left, Nav::Right, Nav::Lt, Nav::Rt] {
            grid.nav(nav);
        }
        grid.scroll_by(10_000.);
        grid.resize(640., 300.);
        assert!(grid.tile().is_none());
        assert!(!grid.locate("app-114"));
        assert!(grid.window().is_empty());
        assert_eq!(grid.scroll, 0.);
        grid.toggle();
        assert_eq!(grid.tile().unwrap().id, "app-0");
        assert!(grid.window().contains(&grid.selected));
    }

    #[test]
    fn app_refresh_preserves_scroll_when_visible_ids_keep_their_order() {
        let mut apps = fixture(128);
        let mut grid = AppGrid::default();
        grid.replace(apps.clone());
        grid.scroll_by(3.5 * ROW_HEIGHT);
        let scroll = grid.scroll;
        let selected = grid.tile().unwrap().id.clone();

        apps[0].title = "Updated".into();
        apps.retain(|app| app.frequent);
        assert!(!grid.replace(apps.clone()));
        assert_eq!(grid.scroll, scroll);
        assert_eq!(grid.tile().unwrap().id, selected);
        assert_eq!(grid.at(0).title, "Updated");

        apps.swap(0, 1);
        assert!(grid.replace(apps));
        assert_eq!(grid.tile().unwrap().id, selected);
    }

    #[test]
    fn row_navigation_and_scroll_keep_selection_in_the_bounded_window() {
        let mut grid = AppGrid::default();
        grid.replace(fixture(900));
        grid.toggle();
        grid.resize(960., 426.);
        for _ in 0..19 {
            grid.nav(Nav::Right);
        }
        assert_eq!(grid.selected, 8);
        for _ in 0..10 {
            grid.nav(Nav::Down);
        }
        assert_eq!(grid.selected, 98);
        assert!(grid.scroll > 0.);
        assert!(grid.window().contains(&grid.selected));
        assert!(grid.window().len() <= 9 * 10);
        grid.scroll_by(100_000.);
        assert!(grid.window().contains(&grid.selected));
        assert_eq!(grid.window().end, grid.order.len());
        grid.nav(Nav::Lt);
        assert_eq!(grid.selected, 0);
        assert_eq!(grid.scroll, 0.);
    }
}
