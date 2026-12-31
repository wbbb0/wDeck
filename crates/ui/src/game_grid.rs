//! Navigation and virtualization for a cover grid, in its content area's
//! logical coordinates. Owners retain their own ordered IDs and actions.
use crate::{scroll::Axis, Cover, GridViewport, Size};
use std::borrow::Cow;
use std::ops::Range;
use wdeck_protocol::{Game, GameTask, GameTaskKind, Nav, PlatformId};

#[derive(Default)]
pub struct TileGrid {
    landscape: bool,
    pub index: usize,
    pub column: usize,
    pub scroll: f32,
    pub columns: usize,
    width: f32,
    pub height: f32,
}

/// Existing cover grids retain their portrait dimensions.
pub type GameGrid = TileGrid;

impl TileGrid {
    pub fn resize(&mut self, width: f32, height: f32) -> bool {
        self.layout(width, height, false)
    }

    pub fn resize_media(&mut self, width: f32, height: f32) -> bool {
        self.layout(width, height, true)
    }

    fn layout(&mut self, width: f32, height: f32, landscape: bool) -> bool {
        if self.landscape == landscape
            && (self.width - width).abs() < 0.1
            && (self.height - height).abs() < 0.1
        {
            return false;
        }
        self.width = width;
        self.height = height;
        self.landscape = landscape;
        self.columns = if landscape {
            ((width - 56.) / 216.).round().clamp(2., 8.) as usize
        } else {
            ((width - 56.) / 124.).floor().clamp(4., 10.) as usize
        };
        true
    }

    pub fn cols(&self) -> usize {
        self.columns.max(1)
    }

    pub fn pitch(&self) -> f32 {
        (self.width - 56.) / self.cols() as f32
    }

    pub fn tile_height(&self) -> f32 {
        if self.landscape {
            (self.pitch() - 16.) * 9. / 16.
        } else {
            ((self.pitch() - 16.) * 1.48).min(self.height * 0.346)
        }
    }

    pub fn line(&self) -> f32 {
        (self.tile_height() + 16.).max(1.)
    }

    fn rows(&self, total: usize) -> Axis {
        let inset = if self.landscape { 8. } else { 68. };
        let visible = ((self.height - inset) / self.line()).max(1.);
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

/// Sparse selection over a fixed snapshot. Selecting all is constant time
/// and does not require every page to have been displayed.
#[derive(Default)]
pub struct Selection {
    pub all: bool,
    pub exceptions: std::collections::HashSet<String>,
}

impl Selection {
    pub fn contains(&self, id: &str) -> bool {
        self.all != self.exceptions.contains(id)
    }

    pub fn toggle(&mut self, id: &str) {
        if !self.exceptions.remove(id) {
            self.exceptions.insert(id.to_owned());
        }
    }

    pub fn count(&self, total: usize) -> usize {
        if self.all {
            total.saturating_sub(self.exceptions.len())
        } else {
            self.exceptions.len()
        }
    }

    pub fn toggle_all(&mut self, total: usize) {
        self.all = self.count(total) != total;
        self.exceptions.clear();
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

fn task_badge(task: &GameTask) -> (&'static str, bool) {
    use GameTaskKind::*;
    match task.kind {
        Idle => ("", false),
        Syncing => ("update", true),
        Uploading => ("dpad-up", true),
        Downloading => ("dpad-down", true),
        PendingUpload => ("pending", false),
        Conflict | ImportPending => ("conflict", false),
        Failed | ImportFailed => ("failure", false),
        Importing => ("package", true),
    }
}

/// Resolve artwork on every visit, including hits in the existing model.
/// No image or text is held here after the corresponding slot goes away.
pub fn cover(
    index: i32,
    game: &Game,
    old: Option<&Cover>,
    mut image: impl FnMut(&str, Size) -> slint::Image,
) -> Option<Cover> {
    let icon = if game.art.cover.is_empty() && !game.art.icon.is_empty() {
        image(&game.art.icon, Size::Icon)
    } else {
        Default::default()
    };
    let pix = image(&game.art.cover, Size::Cover);
    let detail = game.origin();
    let platform = game.runner.platform().map_or("", PlatformId::label);
    let task = game.task.as_ref();
    let (task_icon, task_meter) = task.map(task_badge).unwrap_or_default();
    let status = match task {
        Some(t) if t.percent.is_some() => Cow::Owned(t.label()),
        Some(t) => Cow::Borrowed(t.detail.as_str()),
        None => Cow::Borrowed(""),
    };
    let percent = task
        .filter(|_| task_meter)
        .and_then(|t| t.percent)
        .map(|n| n.min(100));
    let task_fraction = f32::from(percent.unwrap_or_default()) / 100.;
    if old.is_some_and(|v| {
        v.index == index
            && v.id == game.id.as_str()
            && v.title == game.name.as_str()
            && v.detail == detail
            && v.platform == platform
            && v.favorite == game.favorite
            && v.running == game.state.running
            && v.starting == game.state.starting
            && v.paused == game.state.paused
            && v.icon == icon
            && v.pix == pix
            && v.task_icon == task_icon
            && v.task_meter == task_meter
            && v.task_status == status.as_ref()
            && v.task_fraction == task_fraction
            && v.task_percent.is_empty() == percent.is_none()
    }) {
        return None;
    }
    Some(Cover {
        index,
        id: game.id.as_str().into(),
        title: game.name.as_str().into(),
        detail: detail.into(),
        platform: platform.into(),
        icon,
        pix,
        favorite: game.favorite,
        running: game.state.running,
        starting: game.state.starting,
        paused: game.state.paused,
        task_icon: task_icon.into(),
        task_meter,
        task_status: status.as_ref().into(),
        task_fraction,
        task_percent: percent.map(|n| format!("{n}%").into()).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landscape_uses_common_tail_navigation_with_bounded_windows() {
        let mut grid = TileGrid::default();
        grid.resize_media(960., 426.);
        assert_eq!(grid.cols(), 4);
        assert_eq!(grid.tile_height(), (grid.pitch() - 16.) * 9. / 16.);
        grid.focus(10_001, 9999);
        grid.navigate(10_001, Nav::Down);
        grid.reveal(10_001);
        assert_eq!(grid.index, 10_000);
        assert!(grid.window(10_001).contains(&10_000));
        assert!(grid.window(10_001).len() < 40);
        grid.navigate(10_001, Nav::Up);
        assert_eq!(grid.index, 9999);
        let mut set = Selection::default();
        set.toggle("id-2");
        assert_eq!(set.count(10_001), 1);
        set.toggle_all(10_001);
        assert!(set.contains("different-page"));
        assert!(set.exceptions.is_empty());
        set.toggle("id-42");
        assert_eq!(set.count(10_001), 10_000);
        assert!(!set.contains("id-42"));
        set.toggle_all(10_001);
        set.toggle_all(10_001);
        assert_eq!(set.count(10_001), 0);
    }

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
            let mut game = Game {
                favorite: true,
                runner: wdeck_protocol::Runner::Emulated(PlatformId::Switch2),
                task: Some(GameTask {
                    kind,
                    detail: "状态".into(),
                    percent: None,
                }),
                ..Game::default()
            };
            game.state.paused = true;
            let tile = cover(1, &game, None, |_, _| Default::default()).unwrap();
            assert!(cover(1, &game, Some(&tile), |_, _| Default::default()).is_none());
            assert_eq!(tile.task_status, "状态");
            assert_eq!(tile.task_icon, icon);
            assert_eq!(tile.task_meter, meter);
            assert!(tile.task_percent.is_empty());
            assert!(tile.favorite && tile.paused);
            assert_eq!(tile.platform, PlatformId::Switch2.label());
            if meter {
                game.task = Some(GameTask {
                    kind,
                    detail: "处理".into(),
                    percent: Some(58),
                });
                let tile = cover(1, &game, Some(&tile), |_, _| Default::default()).unwrap();
                assert_eq!(tile.task_percent, "58%");
                assert_eq!(tile.task_status, "处理 · 58%");
            }
        }
    }

    #[test]
    fn same_slot_tracks_promotion_task_resets_and_artwork_eviction() {
        let mut game = Game {
            id: "install".into(),
            name: "游戏".into(),
            task: Some(GameTask {
                kind: GameTaskKind::Importing,
                detail: "复制".into(),
                percent: Some(0),
            }),
            ..Game::default()
        };
        game.art.icon = "icon".into();
        let mut requests = Vec::new();
        let icon = slint::Image::from_rgb8(slint::SharedPixelBuffer::new(1, 1));
        let mut image = |path: &str, size| {
            requests.push((path.to_string(), size));
            if path == "icon" {
                icon.clone()
            } else {
                Default::default()
            }
        };
        let pending = cover(3, &game, None, &mut image).unwrap();
        assert_eq!(pending.task_percent, "0%");
        assert!(cover(3, &game, Some(&pending), &mut image).is_none());
        assert_eq!(
            &requests[..2],
            &[("icon".into(), Size::Icon), ("".into(), Size::Cover)]
        );
        assert_eq!(requests[..2], requests[2..]);
        game.task = None;
        let promoted = cover(3, &game, Some(&pending), |_, _| Default::default()).unwrap();
        assert!(promoted.task_percent.is_empty() && !promoted.task_meter);
        assert!(promoted.task_status.is_empty() && promoted.task_icon.is_empty());
        game.art.cover = "new".into();
        let loaded = cover(3, &game, Some(&promoted), |path, size| {
            assert_eq!((path, size), ("new", Size::Cover));
            icon.clone()
        })
        .unwrap();
        assert_eq!(loaded.pix.size().width, 1);
        let cleared = cover(3, &game, Some(&loaded), |_, _| Default::default()).unwrap();
        assert_eq!(cleared, promoted);
        game.id = "replacement".into();
        let other = cover(3, &game, Some(&cleared), |_, _| Default::default()).unwrap();
        assert_eq!(other.id, "replacement");
        game.state.starting = true;
        let starting = cover(3, &game, Some(&other), |_, _| Default::default()).unwrap();
        assert!(starting.starting);
        game.favorite = true;
        assert!(
            cover(3, &game, Some(&starting), |_, _| Default::default())
                .unwrap()
                .favorite
        );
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
            scroll: 12.25,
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
