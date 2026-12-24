//! Sheet geometry in logical units. Layout, directional focus, clipping and
//! rendering share the same rows. No pixel coordinates travel over IPC.
use std::ops::Range;
use wdeck_protocol::{Nav, Page, Style};

#[derive(Default, Clone, Copy, PartialEq)]
pub(crate) struct Metrics {
    pub height: f32,
    pub gap: f32,
    pub head: f32,
    pub pad: f32,
    pub columns: usize,
    grid: bool,
}
impl Metrics {
    pub fn new(p: &Page, width: f32, compact: bool, hide_title: bool) -> Self {
        let (height, gap, pad) = match p.style {
            Style::Tiles => (116., 16., 39.),
            Style::Appearance => (76., 16., 39.),
            Style::Browser => (47., 5., 34.),
            Style::Dialog | Style::Confirm => (49., 7., 20.),
            _ if compact => (53., 6., 12.),
            _ => (54., 8., 36.),
        };
        let available = width
            - 2. * pad
            - if p.art.is_empty() {
                0.
            } else {
                width * 0.31 + 24.
            };
        let (columns, grid) = match p.style {
            Style::Tiles => (2, true),
            Style::Appearance => (4, true),
            _ if p.dialog() || compact => (1, false),
            _ => (
                ((available + gap) / (210. + gap)).floor().clamp(1., 4.) as usize,
                false,
            ),
        };
        let title = if hide_title {
            12.
        } else if compact {
            45.
        } else if p.dialog() {
            59.
        } else {
            48.
        };
        let note = if p.note.is_empty() {
            0.
        } else if p.dialog() {
            44.
        } else {
            26.
        };
        let steps = if p.steps.is_empty() { 0. } else { 56. };
        Self {
            height,
            gap,
            pad,
            head: title + note + steps,
            columns,
            grid,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Row {
    pub fields: Range<usize>,
    pub top: f32,
    pub y: f32,
}
#[derive(Default)]
pub(crate) struct Flow {
    pub metrics: Metrics,
    pub rows: Vec<Row>,
    pub extent: f32,
    pub scroll: f32,
    initialized: bool,
    viewport: f32,
    manual: bool,
    dragging: bool,
}
impl Flow {
    pub fn build(&mut self, p: &Page, metrics: Metrics) {
        self.rows.clear();
        self.metrics = metrics;
        let mut top = metrics.head;
        for (i, f) in p.fields.iter().enumerate() {
            if (metrics.grid || f.inline) && f.section.is_empty() {
                if let Some(last) = self
                    .rows
                    .last_mut()
                    .filter(|r| r.fields.len() < metrics.columns)
                {
                    last.fields.end += 1;
                    continue;
                }
            }
            let y = top + if f.section.is_empty() { 0. } else { 26. };
            self.rows.push(Row {
                fields: i..i + 1,
                top,
                y,
            });
            top = y + metrics.height + metrics.gap;
        }
        self.extent = top + if p.dialog() { 12. } else { 4. };
    }
    fn row(&self, index: usize) -> usize {
        self.rows.partition_point(|r| r.fields.end <= index)
    }
    pub fn siblings(&self, index: usize) -> bool {
        !self.metrics.grid
            && self
                .rows
                .get(self.row(index))
                .is_some_and(|r| r.fields.len() > 1)
    }
    pub fn target(&self, index: usize, nav: Nav) -> usize {
        let i = self.row(index);
        let Some(row) = self.rows.get(i) else {
            return index;
        };
        let col = index - row.fields.start;
        let next = match nav {
            Nav::Lt => return 0,
            Nav::Left if col > 0 => return index - 1,
            Nav::Right if index + 1 < row.fields.end => return index + 1,
            Nav::Up => i.saturating_sub(1),
            Nav::Down => i + 1,
            Nav::Rt => (i + 6).min(self.rows.len() - 1),
            _ => return index,
        };
        let Some(dest) = self.rows.get(next) else {
            return index;
        };
        let column = if self.metrics.grid {
            col
        } else {
            // Pick the destination cell under the current cell's center.
            ((2 * col + 1) * dest.fields.len() - 1) / (2 * row.fields.len())
        };
        dest.fields.start + column.min(dest.fields.len() - 1)
    }
    pub fn follow_focus(&mut self) {
        self.manual = false;
    }
    /// Pan the viewport first. When focus leaves the visible rows, move it
    /// to the nearest complete row so the next controller press is visible.
    pub fn pan(&mut self, index: usize, dy: f32, dragging: bool) -> usize {
        let max = (self.extent - self.viewport).max(0.);
        if self.rows.is_empty() || max == 0. || self.viewport == 0. {
            return index;
        }
        self.manual = true;
        self.dragging = dragging;
        self.scroll = (self.scroll + dy).clamp(0., max);
        let first = self
            .rows
            .partition_point(|r| r.y < self.scroll)
            .min(self.rows.len() - 1);
        let last = self
            .rows
            .partition_point(|r| r.y + self.metrics.height <= self.scroll + self.viewport)
            .saturating_sub(1)
            .max(first);
        let row = self.row(index);
        let dest = &self.rows[row.clamp(first, last)];
        let col = index - self.rows[row].fields.start;
        dest.fields.start + col.min(dest.fields.len() - 1)
    }
    /// Retain the neighboring viewports for animation. A long jump, e.g. a
    /// restored directory cursor, snaps directly into its new window.
    pub fn reveal(
        &mut self,
        index: usize,
        offset: &mut usize,
        viewport: f32,
    ) -> (Range<usize>, bool) {
        let view = viewport.max(self.metrics.height + 16.);
        let max = (self.extent - view).max(0.);
        let old = self.scroll;
        if !self.initialized && *offset > 0 {
            self.scroll = self.rows.get(self.row(*offset)).map_or(0., |r| r.top - 8.);
        }
        if view != self.viewport {
            self.manual = false;
        }
        self.viewport = view;
        let i = self.row(index);
        if let Some(r) = self.rows.get(i) {
            // Preserve a manual position across refresh while focus stays visible.
            self.manual &= r.y >= self.scroll && r.y + self.metrics.height <= self.scroll + view;
            if !self.manual {
                let bottom = r.y + self.metrics.height + 8.;
                if i == 0 && bottom <= view {
                    self.scroll = 0.;
                } else if bottom > self.scroll + view {
                    self.scroll = bottom - view;
                } else if r.top < self.scroll + 8. {
                    self.scroll = r.top - 8.;
                }
            }
        } else {
            self.scroll = 0.;
        }
        self.scroll = self.scroll.clamp(0., max);
        let animate = !self.dragging && self.initialized && (old - self.scroll).abs() <= view;
        self.initialized = true;
        self.dragging = false;
        let before = |y| {
            self.rows
                .partition_point(|r| r.y + self.metrics.height <= y)
        };
        *offset = self
            .rows
            .get(before(self.scroll))
            .map_or(0, |r| r.fields.start);
        let last = self
            .rows
            .partition_point(|r| r.top < self.scroll + 2. * view);
        (before(self.scroll - view)..last, animate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_protocol::Field;
    #[test]
    fn reflow_changes_both_navigation_and_geometry() {
        let mut p = Page::new("form", "Form");
        p.row([
            Field::new("a", "").section("group"),
            Field::new("b", ""),
            Field::new("c", ""),
        ]);
        p.row([Field::new("d", ""), Field::new("e", "")]);
        let mut f = Flow::default();
        f.build(&p, Metrics::new(&p, 960., false, false));
        assert_eq!(f.rows.len(), 2);
        assert_eq!(f.rows[0].y - f.rows[0].top, 26.);
        assert_eq!(f.target(2, Nav::Down), 4);
        assert_eq!(f.target(3, Nav::Left), 3);
        f.build(&p, Metrics::new(&p, 540., false, false));
        assert_eq!(f.rows.len(), 3);
        assert_eq!(f.target(1, Nav::Down), 2);
        assert_eq!(f.target(1, Nav::Right), 1);
        assert!(!f.siblings(2));
    }
    #[test]
    fn scroll_is_bounded_and_keeps_animation_endpoints() {
        let p = Page::new("files", "")
            .style(Style::Browser)
            .fields((0..5000).map(|i| Field::new(i.to_string(), "")));
        let mut f = Flow::default();
        f.build(&p, Metrics::new(&p, 960., false, false));
        let mut offset = 0;
        assert!(!f.reveal(0, &mut offset, 426.).1);
        let (window, ease) = f.reveal(8, &mut offset, 426.);
        assert!(ease && window.contains(&0) && f.scroll > 0.);
        assert!(f.rows[8].y + f.metrics.height <= f.scroll + 426.);
        let (window, ease) = f.reveal(4999, &mut offset, 426.);
        assert!(!ease && window.len() < 20 && window.contains(&4999));
        assert!(offset > window.start);
        let i = f.pan(4999, -160., true);
        assert!(i < 4999);
        let top = f.scroll;
        assert!(!f.reveal(i, &mut offset, 426.).1);
        assert_eq!(f.scroll, top);
        f.follow_focus();
        f.reveal(0, &mut offset, 426.);
        assert_eq!((f.scroll, offset), (0., 0));
    }
}
