use std::ops::Range;
use wdeck_protocol::{Application, Nav};

pub const CELL_WIDTH: f32 = 100.;
pub const ROW_HEIGHT: f32 = 92.;
pub const HEADING_HEIGHT: f32 = 49.;

pub struct AppTile {
    pub id: String,
    pub title: String,
    pub icon: String,
    pub glyph: &'static str,
}

impl AppTile {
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
    pub fn replace(&mut self, apps: &[Application], all: bool) {
        let id = self.tile().map(|tile| tile.id.clone());
        self.tiles = vec![
            AppTile::builtin(":files", "文件管理", "folder"),
            AppTile::builtin(":steam", "Steam", "steam"),
        ];
        self.tiles.extend(
            apps.iter()
                .filter(|app| all || app.pinned)
                .map(|app| AppTile {
                    id: app.id.clone(),
                    title: app.title.clone(),
                    icon: app.icon.clone(),
                    glyph: "file",
                }),
        );
        self.selected = id
            .and_then(|id| self.tiles.iter().position(|tile| tile.id == id))
            .unwrap_or_else(|| self.selected.min(self.tiles.len().saturating_sub(1)));
        self.column = self.selected % self.columns;
        self.reveal();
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

    fn max_scroll(&self) -> f32 {
        (self.tiles.len().div_ceil(self.columns) as f32 - self.visible_rows()).max(0.)
    }

    fn reveal(&mut self) {
        let row = (self.selected / self.columns) as f32;
        self.scroll = self
            .scroll
            .min(row)
            .max(row + 1. - self.visible_rows())
            .clamp(0., self.max_scroll());
    }

    pub fn window(&self) -> Range<usize> {
        let first = (self.scroll.floor() as usize).saturating_sub(2) * self.columns;
        let end = ((self.scroll + self.visible_rows()).ceil() as usize + 2) * self.columns;
        first.min(self.tiles.len())..end.min(self.tiles.len())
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
        self.scroll = (self.scroll + pixels / ROW_HEIGHT).clamp(0., self.max_scroll());
        let first = self.scroll.ceil() as usize;
        let last = ((self.scroll + self.visible_rows()).floor() as usize)
            .saturating_sub(1)
            .max(first);
        let row = (self.selected / self.columns).clamp(first, last);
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
    fn keeps_current_app_by_id_when_items_refresh_or_view_switches() {
        let apps = fixture(32);
        let mut grid = AppGrid::default();
        grid.replace(&apps, true);
        assert!(grid.locate("app-6"));
        grid.replace(&apps, false);
        assert_eq!(grid.tile().unwrap().id, "app-6");
        assert!(!grid.locate("app-7"));
        assert_eq!(grid.tiles[1].id, ":steam");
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
