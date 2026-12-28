use super::*;
use crate::game_grid::{grid_slots, GameGrid};
use crate::scroll::{Drag, Pan};

#[derive(Default)]
pub(super) struct Grid {
    pub(super) grid: GameGrid,
    press: Option<Press>,
    last: Option<(usize, Instant)>,
    loading: bool,
}

struct Press {
    index: Option<usize>,
    pan: Pan,
    offset: f32,
}

fn game(view: &PatchPicker, index: usize) -> Option<&PatchGame> {
    let PatchContent::Games { games, .. } = &view.content else {
        return None;
    };
    games.get(index.checked_sub(view.start)?)
}

impl Grid {
    pub(super) fn cancel(&mut self) {
        self.press = None;
        self.last = None;
    }

    pub(super) fn restore(&mut self, previous: Self, old: &PatchPicker, next: &PatchPicker) {
        if let (PatchContent::Games { query: a, .. }, PatchContent::Games { query: b, games }) =
            (&old.content, &next.content)
        {
            if a == b {
                let index = previous.grid.index;
                // Keep the selected installation when another item changes position.
                if let Some(i) =
                    game(old, index).and_then(|old| games.iter().position(|g| g.id == old.id))
                {
                    self.grid = previous.grid;
                    self.grid.focus(next.total, next.start + i);
                } else if previous.loading && game(next, index).is_some() {
                    self.grid = previous.grid;
                    self.grid.reveal(next.total);
                }
            }
        }
    }

    pub(super) fn select(&self, view: &PatchPicker) -> Option<PatchAction> {
        let game = game(view, self.grid.index)?;
        (!game.id.is_empty() && game.unavailable.is_empty())
            .then_some(PatchAction::Select(self.grid.index))
    }

    pub(super) fn load(&mut self, view: &PatchPicker) -> Option<PatchAction> {
        if self.loading || view.total == 0 || !matches!(view.content, PatchContent::Games { .. }) {
            return None;
        }
        let window = self.grid.window(view.total);
        if game(view, window.start).is_some() && game(view, window.end.saturating_sub(1)).is_some()
        {
            return None;
        }
        self.loading = true;
        Some(PatchAction::Page(self.grid.index))
    }

    pub(super) fn navigate(&mut self, view: &PatchPicker, nav: Nav) -> Option<PatchAction> {
        if nav == Nav::Lt {
            self.grid.focus(view.total, 0);
        } else {
            self.grid.navigate(view.total, nav);
            self.grid.reveal(view.total);
        }
        self.load(view)
    }

    fn hit(&self, c: &Context, view: &PatchPicker, x: f32, y: f32) -> Option<usize> {
        let (index, slot) = self.grid.hit(view.total, &c.w.get_painted_picker(), x, y)?;
        let tile = c.w.get_grid().row_data(slot)?;
        let game = game(view, index)?;
        (!game.id.is_empty() && tile.index == index as i32 && tile.id.as_str() == game.id)
            .then_some(index)
    }

    pub(super) fn gesture(
        &mut self,
        c: &mut Context,
        view: &PatchPicker,
        op: &str,
        x: f32,
        y: f32,
    ) -> Option<PatchAction> {
        match op {
            "down" | "brake" => {
                let index = if op == "down" {
                    self.hit(c, view, x, y)
                } else {
                    None
                };
                if index.is_none() {
                    self.last = None;
                }
                self.press = Some(Press {
                    index,
                    pan: Pan::new(x, y),
                    offset: self.grid.scroll * self.grid.line(),
                });
            }
            "move" | "up" => {
                let mut press = self.press.take()?;
                let now = Instant::now();
                if let Some(drag) = press.pan.update(x, y) {
                    self.last = None;
                    press.index = None;
                    if let Drag::Vertical(pixels) = drag {
                        self.grid.drag_to(view.total, press.offset + pixels);
                        self.grid.follow(view.total);
                        if op == "up" {
                            c.start_scroll(Surface::LibraryGrid, press.pan.velocity(now));
                        }
                    }
                }
                if op == "move" {
                    self.press = Some(press);
                    return None;
                }
                if !press.pan.tap(now) {
                    return self.load(view);
                }
                let index = press
                    .index
                    .filter(|&i| self.hit(c, view, x, y) == Some(i))?;
                self.grid.focus(view.total, index);
                if self.last.take().is_some_and(|(old, at)| {
                    old == index && now.duration_since(at) < Duration::from_millis(400)
                }) {
                    return self.select(view);
                }
                self.last = Some((index, now));
            }
            _ => self.cancel(),
        }
        None
    }

    pub(super) fn render(&mut self, c: &mut Context, view: &PatchPicker) {
        let PatchContent::Games { query, .. } = &view.content else {
            return;
        };
        let grid = &mut self.grid;
        if grid.resize(c.w.get_picker_width(), c.w.get_picker_height()) {
            grid.focus(view.total, grid.index);
        }
        let window = grid.window(view.total);
        c.w.set_library_grid_first(window.start as i32);
        c.w.set_columns(grid.cols() as i32);
        c.w.set_count(view.total as i32);
        c.w.set_current(grid.index as i32);
        c.w.set_dragging(self.press.is_some() || c.scrolling(Surface::LibraryGrid));
        c.w.set_scroll(grid.scroll);
        let tiles = grid_slots(window, |index| {
            let mut tile = Cover {
                index: index as i32,
                ..Default::default()
            };
            if let Some(game) = game(view, index) {
                tile.id = game.id.as_str().into();
                tile.title = game.name.as_str().into();
                tile.favorite = game.favorite;
                tile.pix = c.image(&game.cover, Size::Cover);
            }
            tile
        });
        sync_rows(c.w.get_grid(), tiles, |items| c.w.set_grid(items));
        let detail = if let Some(game) = game(view, grid.index) {
            [&*game.unavailable, &game.name, &game.detail]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("   ·   ")
        } else if view.total != 0 {
            "读取中…".into()
        } else if !query.text.is_empty() || query.favorites {
            "未找到符合条件的游戏，可清除搜索与筛选".into()
        } else {
            "没有可用的 Steam 游戏安装".into()
        };
        c.w.set_picker_detail(detail.into());
    }
}
