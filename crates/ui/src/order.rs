//! One foreground panel owns a rearrangement. Only the final drop crosses IPC.
//! The row key and anchor are interpreted against the original page revision.
use crate::{
    images::Cache, panel::line, scroll::Axis, sync_rows, Action, Deck, Line, OrderView, SheetData,
};
use slint::Model;
use std::time::Instant;
use wdeck_protocol::{EditableList, HudLayout, ListDrop, Nav, Page};

const PITCH: f32 = 60.;
const HANDLE: f32 = 54.;
const PAD: f32 = 30.;
const GUTTER: f32 = 20.;
const THRESHOLD: f32 = 7.;
const TABS: f32 = 56.;

// The same origin is sent to Slint and subtracted from the Rust viewport.
// OrderedList's ScrollSurface continues to deliver board-local coordinates.
fn viewport(layout: Option<HudLayout>, width: f32, height: f32) -> (f32, f32) {
    match layout {
        None => (0., 0.),
        Some(HudLayout::Horizontal) => (0., TABS + (height * 0.24).min(96.)),
        Some(HudLayout::Compact | HudLayout::Vertical) => (width / 3., TABS),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Slot {
    col: usize,
    row: usize,
}

#[derive(Clone, Copy, Debug)]
struct Grab {
    id: usize,
    origin: Slot,
    enabled_row: usize,
    scroll: [f32; 2],
}

#[derive(Clone, Copy, Debug)]
struct Contact {
    id: Option<usize>,
    col: usize,
    handle: bool,
    dragged: bool,
    start: (f32, f32),
    last: (f32, f32),
    offset: (f32, f32),
}

#[derive(Default)]
pub(crate) struct Order {
    catalog: bool,
    // Row numbers address this page only. Frontend slots retain their key while
    // a row is visible, including across cross-column moves and acknowledgments.
    cols: [Vec<usize>; 2],
    rank: Vec<usize>,
    scroll: [f32; 2],
    slots: Vec<String>,
    refresh_rows: bool,
    width: f32,
    height: f32,
    grab: Option<Grab>,
    touch: Option<Contact>,
    pending: bool,
    follow: bool,
    last_tick: Option<Instant>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Response {
    Pass,
    Handled,
    Send(String, String),
}
use Response::*;

impl Order {
    pub fn offsets(&self) -> [f32; 2] {
        self.scroll
    }

    pub fn restore_offsets(&mut self, offsets: [f32; 2]) {
        self.scroll = offsets;
        self.follow = true;
    }

    pub fn load(&mut self, page: &Page, list: &EditableList) {
        self.catalog = matches!(list, EditableList::Catalog { .. });
        let n = page.fields.len();
        let enabled = match list {
            EditableList::Ordered => n,
            EditableList::Catalog { enabled, .. } => (*enabled).min(n),
        };
        self.cols = [(0..enabled).collect(), (enabled..n).collect()];
        self.rank = match list {
            EditableList::Catalog { defaults, .. } => page
                .fields
                .iter()
                .map(|f| defaults.iter().position(|k| *k == f.key).unwrap_or(n))
                .collect(),
            _ => Vec::new(),
        };
        self.touch = None;
        self.grab = None;
        self.pending = false;
        self.refresh_rows = true;
        self.follow = true;
        self.last_tick = None;
    }

    fn axis(&self, col: usize) -> Axis {
        Axis::new(self.cols[col].len(), self.height / PITCH)
    }

    fn slot(&self, id: usize) -> Option<Slot> {
        self.cols.iter().enumerate().find_map(|(col, rows)| {
            rows.iter()
                .position(|&i| i == id)
                .map(|row| Slot { col, row })
        })
    }

    fn column_width(&self) -> f32 {
        if self.catalog {
            (self.width - GUTTER) / 2.
        } else {
            self.width
        }
    }

    fn left(&self, col: usize) -> f32 {
        col as f32 * (self.column_width() + GUTTER)
    }
    fn top(&self, s: Slot) -> f32 {
        (s.row as f32 - self.scroll[s.col]) * PITCH
    }

    fn column(&self, x: f32) -> usize {
        usize::from(self.catalog && x >= self.width / 2.)
    }

    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        let col = self.column(x);
        if !(0. ..self.height).contains(&y)
            || !(0. ..self.column_width()).contains(&(x - self.left(col)))
        {
            return None;
        }
        let top = y + self.scroll[col] * PITCH;
        if top % PITCH >= PITCH - 6. {
            return None;
        }
        self.cols[col].get((top / PITCH) as usize).copied()
    }

    pub fn reveal(&mut self, id: usize) {
        if let Some(s) = self.slot(id) {
            self.scroll[s.col] = self.axis(s.col).reveal(self.scroll[s.col], s.row);
        }
        self.follow = false;
    }

    fn pan(&mut self, col: usize, dy: f32, index: &mut usize) {
        let axis = self.axis(col);
        self.scroll[col] = axis.clamp(self.scroll[col] + dy / PITCH);
        self.follow = false;
        if self.grab.is_none() {
            let current = self
                .slot(*index)
                .filter(|s| s.col == col)
                .map_or(0, |s| s.row);
            if let Some(id) = self.cols[col].get(axis.follow(self.scroll[col], current)) {
                *index = *id
            }
        }
    }

    fn grab(&mut self, id: usize) {
        if let Some(origin) = self.slot(id) {
            self.grab = Some(Grab {
                id,
                origin,
                enabled_row: if origin.col == 0 {
                    origin.row
                } else {
                    self.cols[0].len()
                },
                scroll: self.scroll,
            });
        }
    }

    fn move_to(&mut self, mut to: Slot) {
        let Some(g) = self.grab else { return };
        let Some(from) = self.slot(g.id) else { return };
        if from == to || from.col == 1 && to.col == 1 {
            return;
        }
        self.cols[from.col].remove(from.row);
        if to.col == 1 {
            if let Some(grab) = self.grab.as_mut() {
                grab.enabled_row = from.row;
            }
            to.row = self.cols[1].partition_point(|id| self.rank[*id] < self.rank[g.id]);
        }
        let target = to.row.min(self.cols[to.col].len());
        self.cols[to.col].insert(target, g.id);
        self.scroll[from.col] = self.axis(from.col).clamp(self.scroll[from.col]);
        if to.col == 1 || self.touch.is_none() {
            self.reveal(g.id)
        }
    }

    pub fn cancel(&mut self) {
        self.touch = None;
        self.last_tick = None;
        if let Some(g) = self.grab {
            self.move_to(g.origin);
            self.scroll = g.scroll;
            self.grab = None;
        }
    }

    fn commit(&mut self, page: &Page) -> Response {
        self.touch = None;
        self.last_tick = None;
        let Some(g) = self.grab.take() else {
            return Handled;
        };
        let Some(to) = self.slot(g.id) else {
            return Handled;
        };
        self.reveal(g.id);
        if to == g.origin {
            return Handled;
        }
        let op = if to.col == 1 {
            ListDrop::Disable
        } else if let Some(&next) = self.cols[0].get(to.row + 1) {
            ListDrop::Before(&page.fields[next].key)
        } else {
            ListDrop::End
        };
        let value = op.encode();
        let key = &page.fields[g.id].key;
        if !page.accepts(page.revision, key, &value) {
            self.grab = Some(g);
            self.cancel();
            return Handled;
        }
        self.pending = true;
        Send(key.clone(), value)
    }

    fn activate(&mut self, page: &Page, id: usize) -> Response {
        let Some(f) = page.fields.get(id) else {
            return Handled;
        };
        if !page.accepts(page.revision, &f.key, "") {
            return Handled;
        }
        if self.catalog {
            self.grab(id);
            if let Some(g) = self.grab {
                self.move_to(Slot {
                    col: 1 - g.origin.col,
                    row: self.cols[0].len(),
                });
                self.grab = None;
                self.reveal(id);
                self.pending = true;
            }
        }
        Send(f.key.clone(), String::new())
    }

    fn navigate(&mut self, nav: Nav, index: &mut usize, page: &Page) -> Response {
        if nav == Nav::B {
            if self.touch.is_some() || self.grab.is_some() {
                self.cancel();
                return Handled;
            }
            return Pass;
        }
        if self.touch.is_some() || self.pending {
            return Handled;
        }
        if nav == Nav::Y && self.grab.is_none() {
            return Pass;
        }
        let Some(mut s) = self.slot(*index) else {
            return Handled;
        };
        let holding = self.grab.is_some();
        match nav {
            Nav::A if !holding => return self.activate(page, *index),
            Nav::X if holding => return self.commit(page),
            Nav::X if page.fields[*index].movable_row() => {
                self.grab(*index);
                return Handled;
            }
            Nav::Left if self.catalog && s.col == 1 => {
                s.col = 0;
                if let Some(grab) = self.grab {
                    s.row = grab.enabled_row
                }
            }
            Nav::Right if self.catalog && s.col == 0 => s.col = 1,
            Nav::Up | Nav::Down | Nav::Lt | Nav::Rt if !holding || s.col == 0 => {
                s.row = match nav {
                    Nav::Up => s.row.saturating_sub(1),
                    Nav::Down => s.row + 1,
                    Nav::Lt => 0,
                    _ => self.cols[s.col].len(),
                };
            }
            _ => return Handled,
        }
        if holding {
            self.move_to(s)
        } else if let Some(id) =
            self.cols[s.col].get(s.row.min(self.cols[s.col].len().saturating_sub(1)))
        {
            *index = *id;
            self.reveal(*index);
        }
        Handled
    }

    /// Snap a crossing to the destination column only after clearing a small
    /// hysteresis band. Cursor coordinates are local to the combined viewport.
    fn drag(&mut self, p: Contact) {
        let Some(g) = self.grab else { return };
        let Some(previous) = self.slot(g.id) else {
            return;
        };
        let (x, y) = p.last;
        let col = if self.catalog && (x - self.width * 0.5).abs() < THRESHOLD {
            previous.col
        } else {
            self.column(x)
        };
        let center = y - p.offset.1 + PITCH * 0.5;
        let row = (self.scroll[col] + center / PITCH).max(0.) as usize;
        self.move_to(Slot { col, row });
    }
    fn edge_speed(&self) -> f32 {
        let Some(p) = self.touch.filter(|p| p.dragged && p.handle) else {
            return 0.;
        };
        let (x, y) = p.last;
        if !(0. ..self.width).contains(&x)
            || !(0. ..self.height).contains(&y)
            || self.column(x) != 0
        {
            return 0.;
        }
        let zone = 40.;
        let speed = if y < zone {
            y - zone
        } else {
            (y + zone - self.height).max(0.)
        };
        let cur = self.scroll[0];
        if self.axis(0).clamp(cur + speed) == cur {
            0.
        } else {
            speed * 12.
        }
    }

    fn pointer(&mut self, op: &str, x: f32, y: f32, index: &mut usize, page: &Page) -> Response {
        if !x.is_finite() || !y.is_finite() || self.pending {
            return Handled;
        }
        match op {
            "cancel" => self.cancel(),
            "tick" => {
                if let Some(p) = self.touch {
                    let now = Instant::now();
                    let dt = self.last_tick.replace(now).map_or(0.016, |prev| {
                        now.duration_since(prev).as_secs_f32().min(0.05)
                    });
                    let dy = self.edge_speed() * dt;
                    if dy != 0. {
                        self.pan(0, dy, index);
                        self.drag(p);
                    }
                }
            }
            "wheel" if self.grab.is_none() && self.touch.is_none() => {
                self.pan(self.column(x), -y, index)
            }
            "down" if self.touch.is_none() && self.grab.is_none() => {
                let col = self.column(x);
                let id = self.hit(x, y);
                let offset = (
                    x - self.left(col),
                    y - id.and_then(|i| self.slot(i)).map_or(0., |s| self.top(s)),
                );
                let handle = offset.0 >= self.column_width() - HANDLE
                    && id.is_some_and(|i| page.fields[i].movable_row());
                self.touch = Some(Contact {
                    id,
                    col,
                    handle,
                    dragged: false,
                    start: (x, y),
                    last: (x, y),
                    offset,
                });
            }
            "move" | "up" => {
                let Some(mut p) = self.touch else {
                    return Handled;
                };
                if !p.dragged
                    && ((x - p.start.0).abs() >= THRESHOLD || (y - p.start.1).abs() >= THRESHOLD)
                {
                    p.dragged = true;
                    if let Some(id) = p.id.filter(|_| p.handle) {
                        *index = id;
                        self.grab(id);
                    }
                }
                if p.dragged && !p.handle {
                    self.pan(p.col, p.last.1 - y, index)
                }
                p.last = (x, y);
                self.touch = Some(p);
                if p.dragged && p.handle {
                    self.drag(p)
                }
                if op == "up" {
                    self.touch = None;
                    self.last_tick = None;
                    if p.dragged && p.handle {
                        if (0. ..self.width).contains(&x) && (0. ..self.height).contains(&y) {
                            return self.commit(page);
                        }
                        self.cancel();
                    } else if let Some(id) = p.id.filter(|_| !p.dragged && p.id == self.hit(x, y)) {
                        *index = id;
                        self.reveal(id);
                        if !p.handle {
                            return self.activate(page, id);
                        }
                    }
                }
            }
            _ => {}
        }
        Handled
    }

    pub fn event(&mut self, event: &Action, index: &mut usize, page: &Page) -> Response {
        if let Some(editor) = &page.hud_editor {
            let count = HudLayout::ALL.len();
            let target = match event {
                Action::Nav(Nav::Lb) => Some((editor.layout.index() + count - 1) % count),
                Action::Nav(Nav::Rb) => Some((editor.layout.index() + 1) % count),
                Action::Click(key) => editor.tab(key).map(HudLayout::index),
                _ => None,
            };
            if let Some(tab) = target {
                if self.grab.is_some() || self.touch.is_some() || self.pending {
                    return Handled;
                }
                let key = format!("hud.tab.{tab}");
                if !page.accepts(page.revision, &key, "") {
                    return Handled;
                }
                self.pending = true;
                return Send(key, String::new());
            }
        }
        match event {
            Action::Nav(nav) => self.navigate(*nav, index, page),
            Action::Gesture(s, x, y) if s.starts_with("order:") => {
                self.pointer(&s[6..], *x, *y, index, page)
            }
            Action::WindowBlur | Action::Dismiss | Action::Resize => {
                self.cancel();
                Handled
            }
            Action::Click(_)
            | Action::Change(..)
            | Action::Range(..)
            | Action::Wheel(..)
            | Action::Context(_) => Handled,
            _ => Pass,
        }
    }

    pub fn holding(&self) -> bool {
        self.grab.is_some()
    }
    pub fn can_grab(&self, page: &Page, idx: usize) -> bool {
        !self.pending && page.fields.get(idx).is_some_and(|f| f.movable_row())
    }
    pub fn label(&self, id: usize) -> &'static str {
        if !self.catalog {
            "编辑"
        } else if self.cols[0].contains(&id) {
            "停用"
        } else {
            "启用"
        }
    }

    pub fn render(&mut self, page: &Page, idx: usize, cache: &mut Cache, w: &Deck) -> SheetData {
        let layout = page.hud_editor.as_ref().map(|editor| editor.layout);
        let (list_x, list_y) = viewport(layout, w.get_view_w(), w.get_view_h());
        let width = (w.get_view_w() - list_x - 2. * PAD).max(1.);
        let head = if self.catalog {
            48.
        } else if page.note.is_empty() {
            14.
        } else {
            42.
        };
        let status = if page.error.is_empty() {
            &page.progress
        } else {
            &page.error
        };
        let foot = if status.is_empty() { 8. } else { 38. };
        let height = (w.get_view_h() - list_y - head - foot).max(1.);
        if self.width != width || self.height != height {
            self.width = width;
            self.height = height;
            self.follow = true;
        }
        for c in 0..2 {
            self.scroll[c] = self.axis(c).clamp(self.scroll[c]);
        }
        if self.follow {
            self.reveal(idx)
        }
        let mut visible = Vec::new();
        for c in 0..2 {
            for row in self.axis(c).window(self.scroll[c], 1) {
                visible.push((self.cols[c][row], Slot { col: c, row }));
            }
        }
        // Keep the dragged row alive even while the target column scrolls.
        if let Some(g) = self.grab {
            if !visible.iter().any(|(id, _)| *id == g.id) {
                if let Some(s) = self.slot(g.id) {
                    visible.push((g.id, s));
                }
            }
        }
        let mut lines = w.get_data().lines;
        let mut rows = vec![Line::default(); self.slots.len()];
        let mut vacant = Vec::new();
        let held = self.grab.and_then(|g| self.slot(g.id));
        for (i, k) in self.slots.iter_mut().enumerate() {
            if !visible.iter().any(|(id, _)| page.fields[*id].key == *k) {
                k.clear();
                vacant.push(i);
            }
        }
        let dragging = self.grab.is_some() && self.touch.is_some();
        let mut ghost = -1;
        for (id, s) in visible {
            let f = &page.fields[id];
            let slot = self.slots.iter().position(|k| *k == f.key);
            let mut item = slot
                .filter(|_| !self.refresh_rows)
                .and_then(|i| lines.row_data(i))
                .filter(|row| row.id.as_str() == f.key)
                .unwrap_or_else(|| line(f, cache));
            item.left = self.left(s.col);
            item.top = self.top(s);
            item.column = s.col as i32;
            item.on = id == idx;
            item.can_drag = f.movable_row();
            item.animate_row =
                slot.is_some() && !self.touch.is_some_and(|p| p.dragged && !p.handle);
            let i = slot.or_else(|| vacant.pop()).unwrap_or_else(|| {
                rows.push(Line::default());
                self.slots.push(String::new());
                rows.len() - 1
            });
            if slot.is_none() {
                self.slots[i].clone_from(&f.key)
            }
            if let Some(p) = self.touch.filter(|_| dragging && id == idx) {
                ghost = i as i32;
                item.left = p.last.0 - p.offset.0;
                item.top = p.last.1 - p.offset.1;
            }
            rows[i] = item;
        }
        let steps = if layout.is_none() {
            Default::default()
        } else if self.refresh_rows {
            crate::strings(HudLayout::ALL.map(HudLayout::label))
        } else {
            w.get_data().steps
        };
        self.refresh_rows = false;
        sync_rows(lines.clone(), rows, |items| lines = items);
        SheetData {
            lines,
            title: page.title.as_str().into(),
            steps,
            step: layout.map_or(0, |l| l.index() as i32),
            note: page.note.as_str().into(),
            footer: status.as_str().into(),
            waiting: !page.progress.is_empty() && page.error.is_empty(),
            pad: PAD,
            head,
            foot,
            row_height: PITCH,
            order: OrderView {
                active: true,
                catalog: self.catalog,
                list_x,
                list_y,
                tabs_height: if layout.is_some() { TABS } else { 0. },
                enabled_count: self.cols[0].len() as i32,
                disabled_count: self.cols[1].len() as i32,
                edge: self.edge_speed() != 0.,
                ghost,
                holding: self.holding(),
                width: self.column_width(),
                handle: HANDLE,
                target_left: held.map_or(0., |s| self.left(s.col)),
                target_top: held.map_or(0., |s| self.top(s)),
                first_scroll: self.scroll[0],
                second_scroll: self.scroll[1],
            },
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Panel;
    use wdeck_protocol::{Emphasis, Field};

    fn list(catalog: bool) -> Page {
        let page = Page::new("test", "test").fields([
            Field::new("d", "D").note("detail").action(),
            Field::new("new", "New").confirm(Emphasis::Primary),
            Field::new("b", "B").action(),
            Field::new("a", "A").action(),
            Field::new("c", "C").action(),
        ]);
        if catalog {
            page.catalog_list(2, ["a", "b", "c", "d"].map(str::to_string).to_vec())
        } else {
            page.editable_list(true)
        }
    }
    fn panel(catalog: bool) -> Panel {
        let mut panel = Panel::new(list(catalog));
        let o = panel.order.as_mut().unwrap();
        o.width = 900.;
        o.height = 240.;
        panel
    }
    fn input(p: &mut Panel, ev: Action) -> Response {
        p.order.as_mut().unwrap().event(&ev, &mut p.index, &p.page)
    }
    fn nav(p: &mut Panel, n: Nav) -> Response {
        input(p, Action::Nav(n))
    }
    fn touch(p: &mut Panel, op: &str, x: f32, y: f32) -> Response {
        input(p, Action::Gesture(format!("order:{op}"), x, y))
    }

    #[test]
    fn editor_tabs_use_one_path_and_stay_put_during_a_grab_or_pending_submission() {
        use wdeck_protocol::{HudEditor, HudItem, HudLayout};
        let mut page = list(true);
        page.hud_editor = Some(HudEditor {
            layout: HudLayout::Horizontal,
            transparency: 0,
            items: vec![HudItem::Fps, HudItem::Gpu],
        });
        let mut p = panel(true);
        p.replace(page.clone());
        let tab = || Action::Click("hud.tab.1".into());
        let change = || Send("hud.tab.1".into(), String::new());
        assert_eq!(nav(&mut p, Nav::X), Handled);
        assert_eq!(nav(&mut p, Nav::Rb), Handled);
        assert_eq!(input(&mut p, tab()), Handled);
        assert!(p.order.as_ref().unwrap().holding());
        assert_eq!(nav(&mut p, Nav::B), Handled);
        assert_eq!(input(&mut p, tab()), change());
        assert_eq!(nav(&mut p, Nav::Rb), Handled);
        p.replace(page.clone());
        assert_eq!(touch(&mut p, "down", 420., 10.), Handled);
        assert_eq!(touch(&mut p, "move", 420., 80.), Handled);
        assert!(p.order.as_ref().unwrap().holding());
        assert_eq!(input(&mut p, tab()), Handled);
        assert_eq!(nav(&mut p, Nav::Rb), Handled);
        assert_eq!(touch(&mut p, "cancel", 0., 0.), Handled);
        assert_eq!(nav(&mut p, Nav::Rb), change());
        p.replace(page);
        assert_eq!(
            nav(&mut p, Nav::Lb),
            Send("hud.tab.2".into(), String::new())
        );
        let mut quick = panel(true);
        assert_eq!(input(&mut quick, tab()), Handled);
        assert_eq!(nav(&mut quick, Nav::Rb), Handled);
    }

    #[test]
    fn order_viewport_follows_the_template_in_both_screen_orientations() {
        use wdeck_protocol::HudLayout::*;
        for (w, h) in [(1200., 600.), (660., 800.)] {
            assert_eq!(viewport(None, w, h), (0., 0.));
            let top = viewport(Some(Horizontal), w, h);
            assert_eq!(top.0, 0.);
            for layout in [Compact, Vertical] {
                let left = viewport(Some(layout), w, h);
                assert_eq!(left.0, w / 3.);
                assert!(left.1 > 0. && left.1 < top.1);
                assert!(h - top.1 > 2. * PITCH);
            }
        }
    }

    #[test]
    fn catalog_bookmark_restores_the_row_key_and_both_independent_offsets() {
        let mut p = panel(true);
        assert!(p.locate("a"));
        let order = p.order.as_mut().unwrap();
        order.height = PITCH;
        order.scroll = [0.75, 0.];
        let saved = crate::Bookmark::capture(&p).unwrap();
        let mut other = list(true);
        other.id = "another".into();
        p.replace(other);
        assert_eq!(p.order.as_ref().unwrap().offsets(), [0., 0.]);
        p.replace(list(true));
        assert!(p.locate(&saved.restore(&p.page).unwrap()));
        let order = p.order.as_mut().unwrap();
        order.height = PITCH;
        order.restore_offsets(saved.columns.unwrap());
        order.reveal(p.index);
        assert_eq!(order.offsets(), [0.75, 0.]);
        assert_eq!(p.field().unwrap().key, "a");
    }

    #[test]
    fn sortable_rows_exclude_shortcuts_and_only_submit_on_drop() {
        let mut p = panel(false);
        assert_eq!(p.page.fields.len(), 4);
        assert!(p.footer(Nav::Y).is_some());
        assert_eq!(nav(&mut p, Nav::Y), Pass);
        assert_eq!(nav(&mut p, Nav::A), Send("d".into(), String::new()));
        for n in [Nav::X, Nav::Down, Nav::A, Nav::Y] {
            assert_eq!(nav(&mut p, n), Handled);
        }
        assert_eq!(p.order.as_ref().unwrap().cols[0], [1, 0, 2, 3]);
        assert_eq!(nav(&mut p, Nav::X), Send("d".into(), "before:a".into()));
        // A delayed release or second activation cannot commit a stale layout.
        assert_eq!(nav(&mut p, Nav::A), Handled);
        assert_eq!(touch(&mut p, "up", 885., 100.), Handled);
        p.replace(list(false)); // unchanged replay on write failure
        assert_eq!(p.order.as_ref().unwrap().cols[0], [0, 1, 2, 3]);
        assert_eq!(nav(&mut p, Nav::X), Handled);
        assert_eq!(nav(&mut p, Nav::Rt), Handled);
        assert_eq!(nav(&mut p, Nav::X), Send("d".into(), "end".into()));
        p.replace(list(false).editable_list(false));
        assert!(p.order.is_none());
    }
    #[test]
    fn disabled_has_only_its_catalog_slot_and_cancel_restores_both_lists() {
        let mut p = panel(true);
        for n in [Nav::X, Nav::Right, Nav::Up, Nav::Lt] {
            assert_eq!(nav(&mut p, n), Handled);
        }
        assert_eq!(p.order.as_ref().unwrap().cols, [vec![1], vec![2, 3, 0]]);
        for n in [Nav::Left, Nav::Down, Nav::Right, Nav::Left] {
            assert_eq!(nav(&mut p, n), Handled);
        }
        assert_eq!(p.order.as_ref().unwrap().cols[0], [1, 0]);
        assert_eq!(nav(&mut p, Nav::B), Handled);
        assert_eq!(p.index, 0);
        assert_eq!(p.order.as_ref().unwrap().cols, [vec![0, 1], vec![2, 3]]);
        assert_eq!(nav(&mut p, Nav::B), Pass);
        assert!(p.locate("b"));
        assert_eq!(nav(&mut p, Nav::A), Send("b".into(), String::new()));
        assert_eq!(p.order.as_ref().unwrap().cols, [vec![0], vec![2, 1, 3]]);
        p.replace(list(true));
        assert!(p.locate("a"));
        for n in [Nav::X, Nav::Down, Nav::Left, Nav::Up] {
            assert_eq!(nav(&mut p, n), Handled);
        }
        assert_eq!(nav(&mut p, Nav::X), Send("a".into(), "before:b".into()));
    }
    #[test]
    fn pointer_capture_survives_crossing_and_cancels_on_blur_or_page_change() {
        let mut p = panel(true);
        for interrupt in [Action::WindowBlur, Action::Resize, Action::Dismiss] {
            touch(&mut p, "down", 420., 86.);
            touch(&mut p, "move", 845., 198.);
            assert_eq!(p.order.as_ref().unwrap().cols[1], [2, 1, 3]);
            input(&mut p, interrupt);
            assert_eq!(touch(&mut p, "up", 845., 198.), Handled);
            assert_eq!(p.order.as_ref().unwrap().cols[1], [2, 3]);
        }
        touch(&mut p, "down", 420., 86.);
        touch(&mut p, "move", 845., 198.);
        let mut next = list(true);
        next.revision = 10;
        p.replace(next);
        assert_eq!(touch(&mut p, "up", 845., 198.), Handled);
        touch(&mut p, "down", 420., 86.);
        touch(&mut p, "move", 845., 198.);
        assert_eq!(
            touch(&mut p, "up", 845., 8.),
            Send("b".into(), "disable".into())
        );
    }
    #[test]
    fn row_pan_never_activates_and_handle_drop_obeys_scroll_and_bounds() {
        let mut p = panel(false);
        p.order.as_mut().unwrap().height = 120.;
        touch(&mut p, "down", 888., 20.);
        assert_eq!(touch(&mut p, "up", 888., 20.), Handled);
        assert!(!p.order.as_ref().unwrap().holding());
        touch(&mut p, "down", 100., 90.);
        touch(&mut p, "move", 100., 30.);
        assert_eq!(touch(&mut p, "up", 100., 30.), Handled);
        assert_eq!(p.order.as_ref().unwrap().scroll[0], 1.);
        touch(&mut p, "down", 888., 20.);
        touch(&mut p, "move", 888., 118.);
        assert!(p.order.as_ref().unwrap().edge_speed() > 0.);
        touch(&mut p, "tick", 0., 0.);
        assert!(p.order.as_ref().unwrap().scroll[0] > 1.);
        assert_eq!(touch(&mut p, "up", 900., 125.), Handled);
        assert_eq!(p.order.as_ref().unwrap().scroll[0], 1.);
        touch(&mut p, "down", 888., 20.);
        assert_eq!(
            touch(&mut p, "up", 888., 80.),
            Send("b".into(), "before:c".into())
        );
    }
}
