//! Navigation and virtualization for a cover grid, in its content area's
//! logical coordinates. Owners retain their own ordered IDs and actions.
use crate::{scroll::Axis, Context, Cover, GridViewport, Size};
use std::ops::Range;
use wdeck_protocol::{Game, GameTask, GameTaskKind, Nav, PlatformId};

#[derive(Default)]
pub struct GameGrid {
    pub index: usize,
    pub column: usize,
    pub scroll: f32,
    pub columns: usize,
    width: f32,
    pub height: f32,
}

impl GameGrid {
    pub fn resize(&mut self, width: f32, height: f32) -> bool {
        if (self.width - width).abs() < 0.1 && (self.height - height).abs() < 0.1 {
            return false;
        }
        self.width = width;
        self.height = height;
        self.columns = ((width - 56.) / 124.).floor().clamp(4., 10.) as usize;
        true
    }

    pub fn cols(&self) -> usize {
        self.columns.max(1)
    }

    pub fn pitch(&self) -> f32 {
        (self.width - 56.) / self.cols() as f32
    }

    pub fn tile_height(&self) -> f32 {
        ((self.pitch() - 16.) * 1.48).min(self.height * 0.346)
    }

    pub fn line(&self) -> f32 {
        (self.tile_height() + 16.).max(1.)
    }

    fn rows(&self, total: usize) -> Axis {
        let visible = ((self.height - 68.) / self.line()).max(1.);
        Axis::new(total.div_ceil(self.cols()), visible)
    }

    pub fn window(&self, total: usize) -> Range<usize> {
        let rows = self.rows(total).window(self.scroll, 2);
        rows.start * self.cols()..(rows.end * self.cols()).min(total)
    }

    pub fn reveal(&mut self, total: usize) {
        self.scroll = self
            .rows(total)
            .reveal(self.scroll, self.index / self.cols());
    }

    pub fn focus(&mut self, total: usize, item: usize) {
        self.index = item.min(total.saturating_sub(1));
        self.column = self.index % self.cols();
        self.reveal(total);
    }

    /// Return an unhandled upward move to the owner at the first row.
    /// The preferred column survives navigation through a short last row.
    pub fn navigate(&mut self, total: usize, nav: Nav) -> bool {
        if total == 0 {
            return false;
        }
        let cols = self.cols();
        let col = self.index % cols;
        let row = self.index / cols;
        let last = (total - 1) / cols;
        let at = |row: usize| (row * cols + self.column.min(cols - 1)).min(total - 1);
        match nav {
            Nav::Left if col > 0 => {
                self.index -= 1;
                self.column = col - 1;
            }
            Nav::Right if col + 1 < cols && self.index + 1 < total => {
                self.index += 1;
                self.column = col + 1;
            }
            Nav::Up if row == 0 => return true,
            Nav::Up => self.index = at(row - 1),
            Nav::Down if row < last => self.index = at(row + 1),
            Nav::Rt => self.index = at((row + 2).min(last)),
            _ => {}
        }
        false
    }

    pub fn follow(&mut self, total: usize) {
        if total != 0 {
            let cols = self.cols();
            let row = self.rows(total).follow(self.scroll, self.index / cols);
            self.index = (row * cols + self.column.min(cols - 1)).min(total - 1);
        }
    }

    pub fn drag_to(&mut self, total: usize, pixels: f32) {
        self.scroll = self.rows(total).clamp(pixels / self.line());
    }

    pub fn scroll_by(&mut self, total: usize, pixels: f32) -> bool {
        let old = self.scroll;
        self.scroll = self.rows(total).clamp(old + pixels / self.line());
        self.follow(total);
        self.scroll != old
    }

    pub fn wheel(&mut self, total: usize, dy: f32) {
        self.scroll = self
            .rows(total)
            .clamp(self.scroll - dy.signum() * (dy.abs() / self.line()).clamp(0.24, 1.45));
        self.follow(total);
    }

    /// Only accept the cell painted in the same repeater slot. The painted
    /// scroll may differ from the target even when the selection is current.
    pub fn hit(&self, total: usize, view: &GridViewport, x: f32, y: f32) -> Option<(usize, usize)> {
        if !(0.0..view.width).contains(&x) || !(view.clip_y.max(0.)..view.height).contains(&y) {
            return None;
        }
        let col = cell(x - view.x, view.pitch, view.tw)?;
        let row = cell(y - view.y, view.line, view.th)?;
        if col >= self.cols() {
            return None;
        }
        let item = row.checked_mul(self.cols())?.checked_add(col)?;
        let count = usize::try_from(view.count).ok()?;
        let window = self.window(total);
        if item.checked_sub(usize::try_from(view.first).ok()?)? >= count
            || !window.contains(&item)
            || item % count != item % window.len()
        {
            return None;
        }
        Some((item, item % count))
    }
}

/// Subtract the painted origin before testing gaps, including a clipped edge.
pub fn cell(distance: f32, pitch: f32, size: f32) -> Option<usize> {
    (distance >= 0. && distance % pitch < size).then(|| (distance / pitch).floor() as usize)
}

/// Tiles are drawn and hit-tested by absolute index. Keep overlapping
/// items in the same repeater slots on a scroll of a fixed-size window.
/// Collect in logical order first so image requests retain their priority.
pub fn grid_slots<T>(window: std::ops::Range<usize>, item: impl FnMut(usize) -> T) -> Vec<T> {
    let start = window.start;
    let mut slots: Vec<_> = window.map(item).collect();
    let len = slots.len();
    if len != 0 {
        slots.rotate_right(start % len);
    }
    slots
}

fn task_badge(tile: &mut Cover, task: &GameTask) {
    use GameTaskKind::*;
    tile.task_status = task.label().into();
    tile.task_icon = match task.kind {
        Idle => return,
        Syncing => "update",
        Uploading => "dpad-up",
        Downloading => "dpad-down",
        PendingUpload => "pending",
        Conflict | ImportPending => "conflict",
        Failed | ImportFailed => "failure",
        Importing => "package",
    }
    .into();
    tile.task_meter = matches!(task.kind, Importing | Syncing | Uploading | Downloading);
    if let Some(p) = task.percent.filter(|_| tile.task_meter) {
        let p = p.min(100);
        tile.task_percent = format!("{p}%").into();
        tile.task_fraction = f32::from(p) / 100.;
    }
}

pub fn cover(c: &mut Context, index: i32, game: &Game) -> Cover {
    let mut tile = Cover {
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
        ..Default::default()
    };
    if let Some(task) = &game.task {
        task_badge(&mut tile, task);
    }
    tile
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_badges_do_not_own_running_or_platform_fields() {
        use GameTaskKind::*;
        for (kind, icon, meter) in [
            (Idle, "", false),
            (Uploading, "dpad-up", true),
            (Downloading, "dpad-down", true),
            (Syncing, "update", true),
            (PendingUpload, "pending", false),
            (Conflict, "conflict", false),
            (Failed, "failure", false),
            (Importing, "package", true),
            (ImportPending, "conflict", false),
            (ImportFailed, "failure", false),
        ] {
            let mut tile = Cover {
                favorite: true,
                paused: true,
                platform: "system".into(),
                ..Default::default()
            };
            task_badge(
                &mut tile,
                &GameTask {
                    kind,
                    detail: "状态".into(),
                    percent: None,
                },
            );
            assert_eq!(tile.task_status, "状态");
            assert_eq!(tile.task_icon, icon);
            assert_eq!(tile.task_meter, meter);
            assert!(tile.task_percent.is_empty());
            assert!(tile.favorite && tile.paused && tile.platform == "system");
            if meter {
                task_badge(
                    &mut tile,
                    &GameTask {
                        kind,
                        detail: "处理".into(),
                        percent: Some(58),
                    },
                );
                assert_eq!(tile.task_percent, "58%");
                assert_eq!(tile.task_status, "处理 · 58%");
            }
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
    fn fractional_grid_window_uses_global_slots_and_the_painted_scroll() {
        let mut grid = GameGrid::default();
        grid.resize(823.5, 372.);
        grid.scroll = 12.75;
        let total = 80_000;
        let window = grid.window(total);
        assert!(window.start > 0 && window.len() < 64);
        let view = GridViewport {
            width: 823.5,
            height: 372.,
            pitch: grid.pitch(),
            line: grid.line(),
            tw: grid.pitch() - 16.,
            th: grid.tile_height(),
            x: 36.,
            y: 74. - 12.25 * grid.line(),
            clip_y: 69.,
            first: window.start as i32,
            count: window.len() as i32,
        };
        let slots = grid_slots(window, |i| i);
        let item = 12 * grid.cols() + 1;
        let x = view.x + view.pitch + 3.;
        let (index, slot) = grid.hit(total, &view, x, 80.).unwrap();
        assert_eq!((index, slots[slot]), (item, item));
        assert_eq!(grid.hit(total, &view, x, 68.9), None);
        assert_eq!(grid.hit(total, &view, x - 6., 80.), None);
        assert_eq!(grid.hit(0, &view, x, 80.), None);
        grid.scroll = 113.;
        assert_eq!(grid.hit(total, &view, x, 80.), None);
    }
}
