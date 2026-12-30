use std::ops::Range;
use wdeck_protocol::{Application, ManagementKind, Nav, Role, Route};
use wdeck_ui::scroll::Axis;
use wdeck_ui::{slint::Image, Line};

pub const CELL_WIDTH: f32 = 100.;
pub const ROW_HEIGHT: f32 = 92.;
pub const HEADING_HEIGHT: f32 = 49.;
pub const GALLERY_TITLE: &str = Role::App(ManagementKind::Gallery).caption();
pub const GALLERY_ICON: &str = "gallery";

pub fn builtin_route(key: &str) -> Option<Route> {
    match key {
        "files" => Some(Route::Files(None)),
        "gallery" => Some(Route::Gallery),
        "steam" => Some(Route::Steam),
        _ => None,
    }
}

pub struct AppTile {
    pub id: String,
    pub title: String,
    pub icon: String,
    pub glyph: &'static str,
}

impl AppTile {
    pub fn has_menu(&self) -> bool {
        // Management windows do not participate in application previews.
        self.id != ":gallery"
    }

    pub fn line(&self, old: Option<&Line>, pix: Image) -> Option<Line> {
        if old.is_some_and(|v| {
            v.id == self.id.as_str()
                && v.title == self.title.as_str()
                && v.icon == self.glyph
                && v.pix == pix
        }) {
            return None;
        }
        Some(Line {
            id: self.id.as_str().into(),
            title: self.title.as_str().into(),
            icon: self.glyph.into(),
            pix,
            ..Default::default()
        })
    }

    fn builtin(id: &str, title: &str, glyph: &'static str) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            icon: String::new(),
            glyph,
        }
    }
}

pub struct AppGrid {
    pub tiles: Vec<AppTile>,
    pub columns: usize,
    pub selected: usize,
    pub scroll: f32,
    column: usize,
    height: f32,
}

impl Default for AppGrid {
    fn default() -> Self {
        Self {
            tiles: Vec::new(),
            columns: 9,
            selected: 0,
            scroll: 0.,
            column: 0,
            height: 426.,
        }
    }
}

impl AppGrid {
    pub fn replace(&mut self, apps: &[Application], all: bool) -> bool {
        let mut tiles = vec![
            AppTile::builtin(":files", "文件管理", "folder"),
            AppTile::builtin(":steam", "Steam", "steam"),
            AppTile::builtin(":gallery", GALLERY_TITLE, GALLERY_ICON),
        ];
        tiles.extend(
            apps.iter()
                .filter(|app| all || app.pinned)
                .map(|app| AppTile {
                    id: app.id.clone(),
                    title: app.title.clone(),
                    icon: app.icon.clone(),
                    glyph: "file",
                }),
        );
        let old = std::mem::replace(&mut self.tiles, tiles);
        if old
            .iter()
            .map(|tile| &tile.id)
            .eq(self.tiles.iter().map(|tile| &tile.id))
        {
            return false;
        }
        self.selected = old
            .get(self.selected)
            .and_then(|selected| self.tiles.iter().position(|tile| tile.id == selected.id))
            .unwrap_or_else(|| self.selected.min(self.tiles.len().saturating_sub(1)));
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

    pub fn tile(&self) -> Option<&AppTile> {
        self.tiles.get(self.selected)
    }

    pub fn locate(&mut self, id: &str) -> bool {
        let Some(index) = self.tiles.iter().position(|tile| tile.id == id) else {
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
        Axis::new(self.tiles.len().div_ceil(self.columns), self.visible_rows())
    }
    fn reveal(&mut self) {
        self.scroll = self
            .rows()
            .reveal(self.scroll, self.selected / self.columns);
    }
    pub fn window(&self) -> Range<usize> {
        let rows = self.rows().window(self.scroll, 2);
        rows.start * self.columns..(rows.end * self.columns).min(self.tiles.len())
    }
    pub fn nav(&mut self, nav: Nav) {
        let Some(last) = self.tiles.len().checked_sub(1) else {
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
        self.selected = (row * self.columns + self.column).min(self.tiles.len() - 1);
    }

    pub fn scroll_by(&mut self, pixels: f32) {
        if self.tiles.is_empty() || pixels == 0. {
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
                pinned: index % 2 == 0,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn application_tiles_only_reuse_current_identity_title_glyph_and_icon() {
        let mut app = AppTile::builtin(":files", "文件管理", "folder");
        let first = app.line(None, Image::default()).unwrap();
        assert!(app.line(Some(&first), Image::default()).is_none());
        app.id = "new".into();
        let next = app.line(Some(&first), Image::default()).unwrap();
        assert_eq!(next.id, "new");
        app.title = "标题".into();
        let renamed = app.line(Some(&next), Image::default()).unwrap();
        assert_eq!(renamed.title, "标题");
        app.glyph = "file";
        let changed = app.line(Some(&renamed), Image::default()).unwrap();
        assert_eq!(changed.icon, "file");
        let icon = Image::from_rgb8(wdeck_ui::slint::SharedPixelBuffer::new(2, 2));
        let loaded = app.line(Some(&changed), icon.clone()).unwrap();
        assert!(app.line(Some(&loaded), icon).is_none());
        let evicted = app.line(Some(&loaded), Image::default()).unwrap();
        assert_eq!(evicted.pix.size().width, 0);
    }

    #[test]
    fn keeps_current_app_by_id_when_items_refresh_or_view_switches() {
        let apps = fixture(32);
        let mut grid = AppGrid::default();
        grid.replace(&apps, true);
        assert!(grid.locate("app-6"));
        grid.replace(&apps, false);
        assert_eq!(grid.tile().unwrap().id, "app-6");
        assert!(!grid.locate("app-7"));
        assert_eq!(grid.tiles[1].id, ":steam");
        assert!(grid.locate(":gallery"));
        assert!(!grid.tile().unwrap().has_menu());
        grid.replace(&apps, true);
        assert_eq!(grid.tile().unwrap().id, ":gallery");
    }

    #[test]
    fn app_refresh_preserves_scroll_when_visible_ids_keep_their_order() {
        let mut apps = fixture(128);
        let mut grid = AppGrid::default();
        grid.replace(&apps, false);
        grid.scroll_by(3.5 * ROW_HEIGHT);
        let scroll = grid.scroll;
        let selected = grid.tile().unwrap().id.clone();

        apps[0].title = "Updated".into();
        apps.retain(|app| app.pinned);
        assert!(!grid.replace(&apps, false));
        assert_eq!(grid.scroll, scroll);
        assert_eq!(grid.tile().unwrap().id, selected);
        assert_eq!(grid.tiles[3].title, "Updated");

        apps.swap(0, 1);
        assert!(grid.replace(&apps, false));
        assert_eq!(grid.tile().unwrap().id, selected);
    }

    #[test]
    fn row_navigation_and_scroll_keep_selection_in_the_bounded_window() {
        let mut grid = AppGrid::default();
        grid.replace(&fixture(900), true);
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
        assert_eq!(grid.window().end, grid.tiles.len());
        grid.nav(Nav::Lt);
        assert_eq!(grid.selected, 0);
        assert_eq!(grid.scroll, 0.);
    }
}
