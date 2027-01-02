//! Sheet geometry in logical units. Layout, directional focus, clipping and
//! rendering share the same rows. No pixel coordinates travel over IPC.
use crate::{binding, scroll::Bounds};
use std::ops::Range;
use wdeck_protocol::{Control, Nav, Page, Style};

const CONTROL_CARD_HEIGHT: f32 = 60.;
// At Deck's 960 × 536 reference size the header, hints, tabs, note and
// second primary row leave 250 logical pixels for the plot and fine controls.
const COMPACT_PLOT: f32 = 246.;
const PRIMARY_MIN_WIDTH: f32 = 830.;
const PRIMARY_SHARE: f32 = 0.59;

#[derive(Clone, Copy, PartialEq)]
struct Sources {
    first_result: usize,
    current: usize,
}

impl Sources {
    fn from_page(p: &Page) -> Option<Self> {
        if !p.metadata_tab(0) || p.sources == 0 || p.sources >= p.fields.len() {
            return None;
        }
        Some(Self {
            first_result: p.sources + 1,
            current: p.fields[1..=p.sources]
                .iter()
                .position(|field| field.primary)
                .unwrap_or(0)
                + 1,
        })
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
pub(crate) struct Metrics {
    pub height: f32,
    pub gap: f32,
    pub head: f32,
    pub note_height: f32,
    pub pad: f32,
    pub columns: usize,
    /// Outside the scrolling viewport. Shared with tab and dropdown geometry.
    pub fixed: f32,
    pub inset: f32,
    sources: Option<Sources>,
    gallery: bool,
    grid: bool,
    control_center: bool,
    pinned_card: bool,
    pub theme_preview: bool,
    document: bool,
    pub notice_body_height: f32,
    binding_width: f32,
    pub primary: usize,
    pub split: f32,
    pub available: f32,
    pub curve_height: f32,
}
impl Metrics {
    pub fn rail_len(self) -> usize {
        self.sources.map_or(0, |s| s.first_result)
    }
    fn fixed_fields(self) -> usize {
        self.rail_len() + usize::from(self.pinned_card || self.theme_preview)
    }
    pub fn source(self) -> Option<usize> {
        self.sources.map(|s| s.current)
    }
    pub fn new(p: &Page, width: f32, compact: bool, hide_title: bool) -> Self {
        let sources = Sources::from_page(p);
        let gallery = p.metadata_tab(2);
        let downloads = p.is_download_list();
        let (height, gap, pad) = match p.style {
            _ if downloads => (72., 9., 32.),
            _ if sources.is_some() => (50., 8., 34.),
            _ if p.metadata_tab(1) => (78., 16., 34.),
            _ if gallery => (48., 13., 34.),
            _ if p.game_preview.is_some() => (48., 4., 32.),
            _ if binding::is_picker(&p.id) => (42., 6., 36.),
            _ if p.capacity.is_some() => (48., 7., 32.),
            Style::Tiles => (116., 16., 39.),
            Style::Appearance => (64., 10., (width * 0.036).clamp(16., 36.)),
            Style::ControlCenter => (CONTROL_CARD_HEIGHT, 9., 12.),
            Style::Feed => (86., 8., 12.),
            Style::Reader => (46., 8., 18.),
            Style::Browser => (47., 5., 34.),
            Style::Dialog | Style::Menu | Style::Confirm => (49., 7., 20.),
            _ if compact => (53., 6., 12.),
            _ => (54., 8., 36.),
        };
        let inset = if sources.is_some() {
            (width * 0.235).clamp(135., 250.)
        } else if p.game_preview.is_some() && width >= 860. {
            (width - 2. * pad) * 0.54
        } else {
            0.
        };
        let available = width
            - inset
            - 2. * pad
            - if p.art.is_empty() {
                0.
            } else {
                width * 0.31 + 24.
            };
        let (columns, grid) = match p.style {
            _ if downloads => (1, false),
            _ if binding::is_picker(&p.id) => (usize::MAX, false),
            _ if p.capacity.is_some() => (1, false),
            _ if gallery => (
                ((available + gap) / (195. + gap)).floor().clamp(1., 5.) as usize,
                false,
            ),
            _ if p.metadata_tab(1) => (if available >= 520. { 2 } else { 1 }, false),
            Style::Tiles => (2, true),
            Style::Appearance => (4, false),
            Style::ControlCenter => (2, true),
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
        let note = if p.note.is_empty() || downloads {
            0.
        } else if p.dialog() {
            44.
        } else {
            26.
        };
        let steps = if p.steps.is_empty() || p.tabs {
            0.
        } else {
            56.
        };
        let pinned_card = p.style == Style::ControlDetail && !p.fields.is_empty();
        let theme_preview = p.style == Style::Appearance
            && p.primary_fields.len() == 1
            && p.fields
                .first()
                .is_some_and(|f| matches!(f.control, Control::Read));
        let fixed = if pinned_card {
            pad + CONTROL_CARD_HEIGHT
        } else {
            (if p.tabs { 56. } else { 0. }) + if sources.is_some() { 64. } else { 0. }
        };
        let preview = if p.game_preview.is_some() && inset == 0. {
            318.
        } else {
            0.
        };
        Self {
            height,
            gap,
            pad,
            fixed,
            inset,
            sources,
            gallery,
            head: if p.capacity.is_some() {
                8.
            } else {
                title + note + steps + preview
            },
            columns,
            grid,
            control_center: p.style == Style::ControlCenter,
            pinned_card,
            theme_preview,
            note_height: note,
            document: p.style == Style::Reader,
            notice_body_height: 0.,
            binding_width: if binding::is_picker(&p.id) {
                available.max(1.)
            } else {
                0.
            },
            primary: p.primary_fields.len() - usize::from(theme_preview),
            available,
            split: 0.,
            curve_height: 350.,
        }
    }
    pub fn measure_confirmation(&mut self, height: f32) {
        if height > self.note_height {
            self.head += height - self.note_height;
            self.note_height = height;
            self.document = true;
        }
    }
    pub fn measure_primary(&mut self, page: &Page, view: f32) {
        if self.theme_preview {
            // A read-only primary pane is outside the scrolling focus chain.
            // Keep it visible above the controls when the columns stack.
            if self.available >= PRIMARY_MIN_WIDTH && view <= self.available * 0.85 {
                self.inset = self.primary_width() + 2. * self.gap;
            } else {
                self.fixed = (view * 0.42).clamp(190., 444.).min((view - 90.).max(0.));
            }
            let rows = page.fields.len().saturating_sub(2).div_ceil(self.columns) + 1;
            self.height =
                ((view - self.fixed - self.head - 4.) / rows as f32 - self.gap).clamp(60., 82.);
            return;
        }
        if self.primary == 0 {
            return;
        }
        let mut free = view - self.head - 8.;
        let mut chart = false;
        for field in page.fields.iter().take(self.primary) {
            free -= self.gap;
            if !field.section.is_empty() {
                free -= 26.;
            }
            if matches!(field.control, Control::Curve(_)) {
                chart = true;
            } else {
                free -= self.height;
            }
        }
        self.curve_height = free.clamp(COMPACT_PLOT, 560.);
        // Bound the sticky projection. Large or short forms retain normal
        // single-column virtualization.
        if self.available >= PRIMARY_MIN_WIDTH
            && self.fixed_fields() == 0
            && page.fields.len() <= 64
            && self.primary < page.fields.len()
            && free >= if chart { COMPACT_PLOT } else { 0. }
        {
            self.split = self.primary_width();
        }
    }
    fn primary_width(self) -> f32 {
        (self.available - 2. * self.gap) * PRIMARY_SHARE
    }
    pub fn column(self, i: usize) -> (f32, f32) {
        if self.split == 0. {
            (0., self.available)
        } else if i < self.primary {
            (0., self.split)
        } else {
            let left = self.split + 2. * self.gap;
            (left, self.available - left)
        }
    }
}

#[derive(Debug)]
pub(crate) struct Row {
    pub height: f32,
    pub image: bool,
    pub fields: Range<usize>,
    pub top: f32,
    pub y: f32,
    pub cells: Vec<binding::Cell>,
}
#[derive(Default)]
pub(crate) struct MouseOutline {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}
/// Inline text occupies a gap after its header, never a selectable row.
#[derive(Clone, Copy)]
struct InlineText {
    header: usize,
    action: usize,
    last_action: usize,
    top: f32,
    bottom: f32,
}

#[derive(Default)]
pub(crate) struct Flow {
    pub metrics: Metrics,
    pub rows: Vec<Row>,
    pub extent: f32,
    pub scroll: f32,
    pub mouse: MouseOutline,
    text: Option<InlineText>,
    initialized: bool,
    viewport: f32,
    manual: bool,
    dragging: bool,
}
impl Flow {
    pub fn build(&mut self, p: &Page, metrics: Metrics) {
        if self.metrics.sources != metrics.sources {
            self.scroll = 0.;
            self.manual = false;
        }
        self.rows.clear();
        self.text = None;
        self.mouse = MouseOutline::default();
        self.metrics = metrics;
        let mut top = metrics.head;
        let mut primary_extent = 0.;
        for (i, f) in p.fields.iter().enumerate().skip(metrics.fixed_fields()) {
            if metrics.split > 0. && i == metrics.primary {
                primary_extent = top;
                top = metrics.head;
            }
            let image = metrics.gallery && matches!(f.control, Control::Image(_));
            let pair = if metrics.gallery {
                self.rows
                    .last()
                    .is_some_and(|last| last.image == image && (image || f.inline))
            } else if metrics.control_center {
                i > 0 && f.span < 2 && p.fields[i - 1].span < 2
            } else if p.style == Style::Appearance {
                i > metrics.fixed_fields()
                    && matches!(f.control, Control::Color(_))
                    && matches!(p.fields[i - 1].control, Control::Color(_))
            } else {
                metrics.grid || f.inline
            };
            if pair && metrics.primary == 0 && f.section.is_empty() {
                if let Some(last) = self
                    .rows
                    .last_mut()
                    .filter(|r| r.fields.len() < metrics.columns)
                {
                    last.fields.end += 1;
                    if f.candidate_text && matches!(f.control, Control::Text { secret: false, .. })
                    {
                        let height = last.height.max(78.);
                        top += height - last.height;
                        last.height = height;
                    }
                    continue;
                }
            }
            let separation = if metrics.binding_width > 0. {
                self.rows.last().map_or(0., |last| {
                    let previous = &p.fields[last.fields.start];
                    if binding::is_tab(previous) != binding::is_tab(f)
                        || binding::is_target(previous) != binding::is_target(f)
                    {
                        14.
                    } else if binding::is_mouse(previous) && binding::is_mouse(f) {
                        12.
                    } else {
                        0.
                    }
                })
            } else {
                0.
            };
            let y = top + if f.section.is_empty() { 0. } else { 26. } + separation;
            let height = if f.access_code() {
                if f.value.is_empty() {
                    82.
                } else {
                    258.
                }
            } else if matches!(f.control, Control::Curve(_)) {
                metrics.curve_height
            } else if f.candidate_text && matches!(f.control, Control::Text { secret: false, .. }) {
                78.
            } else if image {
                182.
            } else if p.style == Style::Feed && !crate::notice::header(&f.key) {
                53.
            } else {
                metrics.height
            };
            self.rows.push(Row {
                height,
                image,
                fields: i..i + 1,
                top,
                y,
                cells: Vec::new(),
            });
            top = y + height + metrics.gap;
            if p.style == Style::Feed && !p.notice_expanded.is_empty() && f.key == p.notice_expanded
            {
                // The heading stays in the layout, but only actions can be
                // selected inside an expanded notification.
                let actions = p.fields[i + 1..]
                    .iter()
                    .take_while(|field| crate::notice::action(&field.key));
                let action = actions
                    .clone()
                    .position(|field| !field.disabled)
                    .unwrap_or(0);
                let count = actions.count();
                self.text = Some(InlineText {
                    header: i,
                    action: if count == 0 { i } else { i + 1 + action },
                    last_action: i + count,
                    top: y + height,
                    bottom: y + height + metrics.notice_body_height,
                });
                top += metrics.notice_body_height;
            }
        }
        if metrics.binding_width > 0. {
            for row in &mut self.rows {
                row.cells = binding::cells(
                    &p.fields[row.fields.clone()],
                    metrics.binding_width,
                    metrics.gap,
                );
            }
            let mut mouse_rows = self
                .rows
                .iter()
                .filter(|row| binding::is_mouse(&p.fields[row.fields.start]));
            if let Some(first) = mouse_rows.next() {
                let last = mouse_rows.next_back().unwrap_or(first);
                let body = binding::mouse_body(metrics.binding_width);
                let mouse_top = first.y - 10.;
                let bottom = last.y + metrics.height + 34.;
                self.mouse = MouseOutline {
                    left: body.left,
                    top: mouse_top,
                    width: body.width,
                    height: bottom - mouse_top,
                };
                top = top.max(bottom);
            }
        }
        self.extent = top.max(primary_extent) + if p.dialog() { 12. } else { 4. };
    }
    pub fn row_y(&self, index: usize) -> Option<f32> {
        if index < self.metrics.fixed_fields() || self.metrics.document {
            return None;
        }
        // The measured paragraph changes the first action's y, but the
        // viewport stays anchored to the beginning of the notification.
        let index = self
            .text
            .filter(|text| text.action == index)
            .map_or(index, |text| text.header);
        self.rows.get(self.row(index)).map(|row| row.y)
    }
    fn row(&self, index: usize) -> usize {
        self.rows.partition_point(|r| r.fields.end <= index)
    }
    pub fn siblings(&self, index: usize) -> bool {
        index >= self.metrics.fixed_fields()
            && !self.metrics.grid
            && self
                .rows
                .get(self.row(index))
                .is_some_and(|r| r.fields.len() > 1)
    }
    pub fn target(&self, index: usize, nav: Nav) -> usize {
        let group = self.metrics.primary;
        if group > 0 && index < self.rows.len() {
            match nav {
                Nav::Right if index < group && group < self.rows.len() => return group,
                Nav::Left if index >= group => return 0,
                Nav::Up if index == group && self.metrics.split > 0. => return index,
                _ => {}
            }
        }
        if self.metrics.pinned_card {
            if index == 0 {
                return match nav {
                    Nav::Down | Nav::Rt if !self.rows.is_empty() => 1,
                    _ => 0,
                };
            }
            if index == 1 && nav == Nav::Up {
                return 0;
            }
        }
        if let Some(s) = self.metrics.sources {
            if index < s.first_result {
                return match nav {
                    Nav::Lt => 0,
                    Nav::Up => index.saturating_sub(1),
                    Nav::Down if index == 0 => s.current,
                    Nav::Down => (index + 1).min(s.first_result - 1),
                    Nav::Right if index > 0 && !self.rows.is_empty() => s.first_result,
                    _ => index,
                };
            }
            if nav == Nav::Left
                && self
                    .rows
                    .get(self.row(index))
                    .is_some_and(|r| index == r.fields.start)
            {
                return s.current;
            }
            if nav == Nav::Up && self.row(index) == 0 {
                return 0;
            }
        }
        let i = self.row(index);
        let Some(row) = self.rows.get(i) else {
            return index;
        };
        let col = index - row.fields.start;
        let next = match nav {
            Nav::Lt => return self.notice_target(usize::from(self.metrics.theme_preview)),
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
        let column = if let Some(current) = row.cells.get(col) {
            let center = current.center();
            dest.cells
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (a.center() - center)
                        .abs()
                        .total_cmp(&(b.center() - center).abs())
                })
                .map_or(col, |(i, _)| i)
        } else if dest.image && !row.image && row.fields.len() == 1 {
            0
        } else if self.metrics.grid || (row.image && dest.image) {
            col
        } else {
            // Pick the destination cell under the current cell's center.
            ((2 * col + 1) * dest.fields.len() - 1) / (2 * row.fields.len())
        };
        let target = dest.fields.start + column.min(dest.fields.len() - 1);
        if nav == Nav::Up && self.notice_header(target) {
            return target.checked_sub(1).unwrap_or(index);
        }
        self.notice_target(target)
    }
    pub fn follow_focus(&mut self) {
        self.manual = false;
    }

    /// Going back up from a later button, or tapping a visible button,
    /// targets the action itself. Only entering from above starts at the title.
    pub fn follow_row(&mut self, index: usize) {
        self.manual = self.text.is_some_and(|text| text.action == index);
        if self.manual {
            if let Some(row) = self.rows.get(self.row(index)) {
                self.scroll = self.scroll.min((row.y - 8.).max(0.));
            }
        }
    }

    pub fn notice_body_top(&self) -> f32 {
        self.text.map_or(0., |text| text.top)
    }

    pub fn notice_extra(&self) -> f32 {
        self.text.map_or(0., |text| {
            self.rows
                .get(self.row(text.last_action))
                .map_or(text.bottom, |row| text.bottom.max(row.y + row.height))
                - text.top
        })
    }

    pub fn notice_header(&self, index: usize) -> bool {
        self.text.is_some_and(|text| index == text.header)
    }

    pub fn notice_target(&self, index: usize) -> usize {
        self.text
            .filter(|text| index == text.header && text.action < self.rows.len())
            .map_or(index, |text| text.action)
    }

    // Include the first action so a short expansion near the bottom of the
    // viewport shows what can be done without pushing the header offscreen.
    fn text_end(&self, text: InlineText) -> f32 {
        self.rows
            .get(self.row(text.action))
            .map_or(text.bottom, |next| next.y + next.height)
    }

    pub fn hidden_notice_target(&self, index: usize) -> bool {
        self.text.is_some_and(|text| {
            index == text.header
                || (index == text.action
                    && self.viewport > 0.
                    && self.text_end(text) > self.scroll + self.viewport + 0.5)
        })
    }

    pub fn reading(&self) -> bool {
        self.metrics.document
            && (self.rows.is_empty()
                || self.metrics.head + self.metrics.height > self.scroll + self.viewport + 0.5)
    }
    /// Traverse continuous text before moving between the actions below it.
    pub fn read_step(&mut self, index: usize, nav: Nav) -> bool {
        if let Some(text) = self.text.filter(|text| index == text.action) {
            let start = (text.top - self.metrics.height - 8.).max(0.);
            let end = self.text_end(text) + 8. - self.viewport;
            let target = match nav {
                Nav::Up if self.scroll > start + 0.5 => (self.scroll - 72.).max(start),
                Nav::Down if self.scroll < end - 0.5 => (self.scroll + 72.).min(end),
                Nav::Rt if self.scroll < end - 0.5 => {
                    (self.scroll + (self.viewport - 40.).max(72.)).min(end)
                }
                _ => return false,
            };
            let before = self.scroll;
            self.pan(index, target - before, false);
            return self.scroll != before;
        }
        if !self.metrics.document || index != 0 {
            return false;
        }
        let delta = match nav {
            Nav::Lt => -self.scroll,
            Nav::Up if self.scroll > 0. => -72.,
            Nav::Down if self.reading() => 72.,
            Nav::Rt if self.reading() => (self.viewport - 40.).max(72.),
            _ => return false,
        };
        self.pan(index, delta, false);
        true
    }
    /// Pan the viewport first. When focus leaves the visible rows, move it
    /// to the nearest complete row so the next controller press is visible.
    pub fn pan(&mut self, index: usize, dy: f32, dragging: bool) -> usize {
        let bounds = Bounds::new(self.extent, self.viewport);
        if self.extent <= self.viewport || self.viewport == 0. {
            return index;
        }
        self.manual = true;
        self.dragging = dragging;
        self.scroll = bounds.clamp(self.scroll + dy);
        if self.rows.is_empty() || self.reading() {
            return 0;
        }
        if let Some(text) = self.text {
            if self.scroll > text.top - self.metrics.height
                && self.scroll + self.viewport < self.text_end(text)
            {
                return self.notice_target(text.header);
            }
        }
        let pinned = if self.metrics.split > 0. {
            self.metrics.primary
        } else {
            0
        };
        let first = pinned
            + self.rows[pinned..]
                .partition_point(|r| r.y < self.scroll)
                .min(self.rows.len() - 1 - pinned);
        let end = pinned
            + self.rows[pinned..]
                .partition_point(|r| r.y + r.height <= self.scroll + self.viewport);
        let row = self.row(index);
        let dest = &self.rows[Bounds::follow(row, first, end)];
        let col = index.saturating_sub(self.rows[row].fields.start);
        self.notice_target(dest.fields.start + col.min(dest.fields.len() - 1))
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
        let bounds = Bounds::new(self.extent, view);
        let old = self.scroll;
        if !self.initialized && *offset > 0 {
            self.scroll = self.rows.get(self.row(*offset)).map_or(0., |r| r.top - 8.);
        }
        if view != self.viewport {
            self.manual = false;
        }
        self.viewport = view;
        let i = self.row(index);
        if index < self.metrics.fixed_fields()
            || self.metrics.split > 0. && index < self.metrics.primary
        {
            // A pinned title or source rail stays fixed as the list scrolls.
        } else if let Some(r) = self.rows.get(i) {
            // Preserve a manual position across refresh while focus stays visible.
            self.manual &= (r.y >= self.scroll && r.y + r.height <= self.scroll + view)
                || self.text.is_some_and(|text| {
                    index == text.action
                        && self.scroll < self.text_end(text)
                        && self.scroll + view > text.top - self.metrics.height
                });
            if self.metrics.document && i == 0 {
                // Enter at the heading even if the first button is many screens away.
                self.scroll = self.scroll.min((r.y - 8.).max(0.));
            } else if !self.manual {
                let mut start = if i == 0 { 0. } else { r.top - 8. };
                let mut bottom = r.y + r.height + 8.;
                if let Some(text) = self.text.filter(|text| text.action == index) {
                    start = (text.top - self.metrics.height - 8.).max(0.);
                    bottom = bottom.min(start + view);
                }
                self.scroll = bounds.reveal(self.scroll, start..bottom);
            }
        } else if !self.metrics.document {
            self.scroll = 0.;
        }
        self.scroll = bounds.clamp(self.scroll);
        let animate = !self.dragging && self.initialized && (old - self.scroll).abs() <= view;
        self.initialized = true;
        self.dragging = false;
        if self.metrics.split > 0. {
            *offset = 0;
            return (0..self.rows.len(), animate);
        }
        let before = |y| self.rows.partition_point(|r| r.y + r.height <= y);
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
    fn ordinary_primary_controls_share_right_hand_scrolling_and_stack_on_short_views() {
        let p = Page::new("palette", "")
            .fields((0..30).map(|i| Field::new(i.to_string(), "").action()))
            .primary_fields(&["0", "1"]);
        let mut flow = Flow::default();
        let mut m = Metrics::new(&p, 1200., false, true);
        m.measure_primary(&p, 440.);
        flow.build(&p, m);
        assert!(m.split > 0.);
        assert_eq!(flow.rows[0].y, flow.rows[2].y);
        assert_eq!(flow.target(0, Nav::Right), 2);
        assert_eq!(flow.target(20, Nav::Left), 0);
        let (rows, _) = flow.reveal(25, &mut 0, 440.);
        let before = flow.scroll;
        assert_eq!(rows, 0..30);
        assert!(before > 0.);
        flow.reveal(0, &mut 0, 440.);
        assert_eq!(before, flow.scroll);
        let index = flow.pan(0, 10., true);
        assert!(index > 1);
        let mut m = Metrics::new(&p, 1200., false, true);
        m.measure_primary(&p, 112.);
        flow.build(&p, m);
        assert_eq!(m.split, 0.);
        assert!(flow.rows[1].y < flow.rows[2].y);
        assert_eq!(flow.target(2, Nav::Up), 1);
    }

    #[test]
    fn opening_a_low_header_reveals_the_text_and_first_action_together() {
        let mut p = Page::new("rail.notices", "").style(Style::Feed);
        for i in 0..4 {
            p.push(Field::new(format!("notices.open.{i}"), "").action());
        }
        p.notice_expanded = "notices.open.3".into();
        p.push(Field::new("notices.close", "").action());
        p.push(Field::new("open.warnings", "").action());
        let mut m = Metrics::new(&p, 337., true, true);
        m.notice_body_height = 80.;
        let mut flow = Flow::default();
        flow.build(&p, m);
        assert_eq!(flow.notice_extra(), 80. + m.gap + flow.rows[4].height);
        assert_eq!(flow.target(2, Nav::Down), 4);
        assert_eq!(flow.target(4, Nav::Up), 2);
        flow.reveal(4, &mut 0, 380.);
        assert!(flow.scroll > 0. && flow.rows[3].y >= flow.scroll);
        assert!(flow.rows[4].y + flow.rows[4].height <= flow.scroll + 380.);
    }

    #[test]
    fn expanded_feed_scrolls_text_before_exposing_actions_and_keeps_a_bounded_window() {
        let mut p = Page::new("rail.notices", "").style(Style::Feed);
        p.notice_expanded = "notices.open.0".into();
        p.push(Field::new(p.notice_expanded.clone(), "").action());
        for index in 0..12 {
            p.push(Field::new(format!("notices.action.{index}"), "").action());
        }
        for i in 1..192 {
            p.push(Field::new(format!("notices.open.{i}"), "").action());
        }
        let mut m = Metrics::new(&p, 337., true, true);
        m.notice_body_height = 2200.;
        let mut flow = Flow::default();
        flow.build(&p, m);
        assert_eq!(flow.rows.len(), 204);
        assert_eq!(flow.rows[1].y, flow.notice_body_top() + 2200. + m.gap);
        let mut offset = 0;
        flow.reveal(1, &mut offset, 380.);
        assert!(flow.hidden_notice_target(1));
        assert!(flow.read_step(1, Nav::Rt));
        assert!(flow.hidden_notice_target(1));
        let before = flow.scroll;
        let (window, _) = flow.reveal(1, &mut offset, 380.);
        assert_eq!(before, flow.scroll);
        assert!(window.len() < 24);
        assert_eq!(flow.pan(1, 400., true), 1);
        for _ in 0..10 {
            if !flow.read_step(1, Nav::Rt) {
                break;
            }
            flow.reveal(1, &mut offset, 380.);
        }
        assert!(!flow.read_step(1, Nav::Down));
        assert_eq!(flow.target(1, Nav::Down), 2);
        assert!(flow.rows[1].y + flow.rows[1].height <= flow.scroll + 380.);
        assert!(!flow.hidden_notice_target(1));
        assert!(flow.read_step(1, Nav::Up));
        assert!(flow.hidden_notice_target(1));
        while flow.read_step(1, Nav::Up) {}
        assert_eq!(flow.target(1, Nav::Up), 1);
        assert_eq!(flow.scroll, flow.rows[0].y - 8.);
    }

    #[test]
    fn source_navigation_stays_in_the_selected_column_and_only_scrolls_results() {
        let mut p = Page::new("editor/task/0", "").fields([
            Field::new("query", "").edit(40),
            Field::new("one", "").action(),
            Field::new("two", "").action().primary(),
            Field::new("local", "").action(),
        ]);
        p.tabs = true;
        p.metadata_editor = true;
        p.sources = 3;
        p.steps = vec!["搜索".into(), "文字".into()];
        p.fields
            .extend((0..100).map(|i| Field::new(format!("work-{i}"), "").action()));
        let mut flow = Flow::default();
        let metrics = Metrics::new(&p, 960., false, true);
        assert_eq!(metrics.fixed, 120.);
        assert_eq!(metrics.head, 12.);
        flow.build(&p, metrics);
        assert_eq!(flow.rows[0].fields, 4..5);
        assert_eq!(flow.target(0, Nav::Down), 2);
        assert_eq!(flow.target(2, Nav::Right), 4);
        assert_eq!(flow.target(4, Nav::Left), 2);
        assert_eq!(flow.target(4, Nav::Up), 0);
        assert_eq!(flow.target(3, Nav::Down), 3);
        let mut offset = 0;
        flow.reveal(0, &mut offset, 300.);
        let cursor = flow.pan(0, 360., true);
        assert!(cursor > 4 && flow.scroll > 0.);
        assert_eq!(flow.target(cursor, Nav::Left), 2);
        flow.reveal(2, &mut offset, 300.);
        assert!(flow.scroll > 0.);
        p.fields[2].primary = false;
        p.fields[1].primary = true;
        flow.build(&p, Metrics::new(&p, 960., false, true));
        assert_eq!(flow.scroll, 0.);
    }

    #[test]
    fn gallery_groups_only_picture_rows_and_reveals_the_full_tile() {
        let mut p = Page::new("editor/task/2", "");
        p.tabs = true;
        p.metadata_editor = true;
        p.step = 2;
        p.push(Field::new("open", "").action());
        p.fields
            .extend((0..10).map(|i| Field::new(format!("pic-{i}"), "").image("")));
        p.push(Field::new("more", "").action());
        let metrics = Metrics::new(&p, 960., false, true);
        assert_eq!(metrics.fixed, 56.);
        let mut flow = Flow::default();
        flow.build(&p, metrics);
        assert_eq!(
            flow.rows
                .iter()
                .map(|row| row.fields.clone())
                .collect::<Vec<_>>(),
            vec![0..1, 1..5, 5..9, 9..11, 11..12]
        );
        assert_eq!(flow.target(0, Nav::Down), 1);
        assert_eq!(flow.target(3, Nav::Down), 7);
        assert_eq!(flow.target(7, Nav::Down), 10);
        assert_eq!(flow.target(10, Nav::Down), 11);
        let mut offset = 0;
        flow.reveal(10, &mut offset, 300.);
        assert!(flow.rows[3].y + flow.rows[3].height <= flow.scroll + 300.);
        assert!(flow.rows[3].height > flow.rows[4].height);
    }

    #[test]
    fn a_pinned_card_and_the_scrollable_device_rows_share_one_focus_chain() {
        let mut p = Page::new("detail", "").style(Style::ControlDetail);
        p.push(Field::new("head", "Wi-Fi").toggle(true));
        for i in 0..32 {
            p.push(Field::new(i.to_string(), "row").action());
        }
        let m = Metrics::new(&p, 337., true, true);
        let mut flow = Flow::default();
        flow.build(&p, m);
        assert_eq!(m.fixed, 72.);
        assert_eq!(flow.rows[0].fields, 1..2);
        assert_eq!(flow.target(0, Nav::Down), 1);
        assert_eq!(flow.target(1, Nav::Up), 0);
        assert_eq!(flow.target(0, Nav::Right), 0);
        let mut offset = 0;
        flow.reveal(32, &mut offset, 340. - m.fixed);
        let scroll = flow.scroll;
        assert!(scroll > 0.);
        flow.reveal(0, &mut offset, 340. - m.fixed);
        assert_eq!(flow.scroll, scroll);
        flow.reveal(1, &mut offset, 340. - m.fixed);
        assert_eq!(flow.scroll, 0.);
        p.fields.truncate(1);
        flow.build(&p, m);
        assert_eq!(flow.target(0, Nav::Down), 0);
    }

    #[test]
    fn control_center_keeps_card_columns_and_full_width_sliders() {
        for (count, expected) in [
            (0, vec![0..1, 1..2]),
            (1, vec![0..1, 1..2, 2..3]),
            (3, vec![0..2, 2..3, 3..4, 4..5]),
            (6, vec![0..2, 2..4, 4..6, 6..7, 7..8]),
        ] {
            let mut page = Page::new("controls", "控制中心").style(Style::ControlCenter);
            for id in 0..count {
                page.push(
                    Field::new(format!("card.{id}"), "")
                        .toggle(id % 2 == 0)
                        .span(1),
                );
            }
            page.push(Field::new("brightness", "").range(1, 100, 1, 40).span(2));
            page.push(Field::new("volume", "").range(0, 100, 5, 60).span(2));
            let mut flow = Flow::default();
            flow.build(&page, Metrics::new(&page, 337., true, false));
            let rows: Vec<_> = flow.rows.iter().map(|row| row.fields.clone()).collect();
            assert_eq!(rows, expected);
            assert_eq!(flow.target(count, Nav::Right), count);
            assert_eq!(flow.target(count, Nav::Down), count + 1);
            if count > 0 {
                assert_eq!(flow.target(count - 1, Nav::Down), count);
                assert_eq!(flow.target(count, Nav::Up), (count - 1) / 2 * 2);
            }
            if count >= 2 {
                assert_eq!(flow.target(0, Nav::Right), 1);
            }
            if count == 6 {
                assert_eq!(flow.target(1, Nav::Down), 3);
            }
        }
    }
    #[test]
    fn long_document_starts_at_heading_and_only_visible_actions_receive_focus() {
        for with_action in [false, true] {
            let mut p = Page::new("article", "通知").style(Style::Reader);
            if with_action {
                p.push(Field::new("open", "查看任务").action());
            }
            let mut metrics = Metrics::new(&p, 337., true, false);
            metrics.head = 1100.;
            let mut flow = Flow::default();
            flow.build(&p, metrics);
            let mut offset = 0;
            flow.reveal(0, &mut offset, 460.);
            assert_eq!(flow.scroll, 0.);
            assert!(flow.reading());
            assert!(flow.read_step(0, Nav::Rt));
            flow.reveal(0, &mut offset, 460.);
            assert!(flow.scroll > 0. && flow.reading());
            flow.read_step(0, Nav::Rt);
            flow.reveal(0, &mut offset, 460.);
            assert_ne!(flow.reading(), with_action);
            flow.read_step(0, Nav::Lt);
            flow.reveal(0, &mut offset, 460.);
            assert!(flow.reading());
            assert_eq!(flow.scroll, 0.);
        }
    }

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
