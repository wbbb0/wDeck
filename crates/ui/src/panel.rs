use crate::{
    binding, capacity,
    images::{Cache, Size},
    layout::{Flow, Metrics},
    strings, sync_rows, ControlActions, Cover, Deck, Line, PreviewView, SheetData,
};
use slint::ComponentHandle;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use wdeck_protocol::{Control, Emphasis, Field, Nav, Navigation, Page, Style};

const DOUBLE_PRESS: Duration = Duration::from_millis(450);

#[cfg(test)]
mod appearance;

pub(crate) enum Pane {
    Main,
    Detail,
    Files(crate::browser::Target),
}

pub(crate) fn fresh_y(last: &mut Option<Instant>, now: Instant) -> bool {
    last.replace(now)
        .is_none_or(|previous| now.duration_since(previous) >= DOUBLE_PRESS)
}

#[derive(Default)]
pub struct Panel {
    pub(crate) editor: Option<Box<crate::curve::Editor>>,
    pub(crate) picker: Option<wdeck_protocol::PatchMode>,
    pub page: Page,
    pub index: usize,
    pub offset: usize,
    footer: Vec<Field>,
    private_controls: bool,
    code: Option<(String, u32, slint::Image)>,
    pub(super) waiting: Option<u64>,
    pub(super) touched: bool,
    pub(crate) order: Option<crate::order::Order>,
    button: Option<Nav>,
    guard_until: Option<Instant>,
    flow: Flow,
    capacity: capacity::Layout,
    viewport: Option<(f32, bool, bool)>,
    pub choice: Option<Choice>,
    // A cursor is an opening hint, not a second owner of the current row.
    last_cursor: Option<(String, u64)>,
    range: Option<RangeIntent>,
}
struct RangeIntent {
    token: String,
    value: i32,
    sequence: Option<u64>,
}
pub struct Choice {
    pub field: String,
    pub revision: u64,
    /// Local dialogs stay underneath their choice. Remote parents are
    /// already held by Context and remain the sole authority for writes.
    pub local_parent: Option<Box<Panel>>,
}

impl Panel {
    fn choice_page(field: &Field) -> Option<(Page, usize)> {
        let Control::Choice { items, index } = &field.control else {
            return None;
        };
        if field.disabled || items.is_empty() {
            return None;
        }
        let values = field.choice_values.as_deref();
        if let Some(ids) = values {
            let mut seen = HashSet::with_capacity(ids.len());
            if *index >= items.len()
                || items.len() != ids.len()
                || ids.iter().any(|id| id.is_empty() || !seen.insert(id))
            {
                eprintln!("wdeck-ui: invalid or ambiguous choice values");
                return None;
            }
        }
        let page = Page::new("choice", &field.label)
            .style(Style::Dialog)
            .fields(items.iter().enumerate().map(|(i, label)| {
                let key = values.map_or_else(|| i.to_string(), |ids| ids[i].clone());
                Field::choice_row(key, label, *index == i)
            }));
        Some((page, (*index).min(items.len() - 1)))
    }

    pub(crate) fn dropdown(field: &Field, revision: u64, local: &mut Option<Self>) -> Option<Self> {
        let (page, index) = Self::choice_page(field)?;
        let mut menu = Self::new(page);
        menu.index = index;
        menu.choice = Some(Choice {
            field: field.key.clone(),
            revision,
            local_parent: local.take().map(Box::new),
        });
        Some(menu)
    }

    /// A local popup borrows the parent's permit, never the popup row number.
    pub(crate) fn refresh_choice(&mut self, parent: &Panel, next: &Page) -> Option<()> {
        let choice = self.choice.as_ref()?;
        let old = parent.page.field(&choice.field)?;
        let fresh = next.field(&choice.field)?;
        if choice.local_parent.is_some()
            || !parent.page.same_sheet(next)
            || parent.has_new_cursor(next)
            || choice.revision != parent.page.revision
        {
            return None;
        }
        if choice.revision == next.revision && old == fresh {
            return Some(());
        }
        parent.renewed_edit(Some(next), &choice.field, choice.revision)?;
        if old.choice_values.is_none() {
            // Indexed controls can only reuse an identical, unambiguous snapshot.
            let Control::Choice { items, .. } = &old.control else {
                return None;
            };
            let mut seen = HashSet::with_capacity(items.len());
            if !items.iter().all(|s| seen.insert(s)) {
                return None;
            }
        }
        if old.control != fresh.control || old.choice_values != fresh.choice_values {
            let (page, _) = Self::choice_page(fresh)?;
            page.field(&self.field()?.key)?;
            self.replace(page);
        }
        self.choice.as_mut()?.revision = next.revision;
        Some(())
    }

    pub(crate) fn has_new_cursor(&self, next: &Page) -> bool {
        !next.cursor.is_empty()
            && (!self.page.same_sheet(next)
                || self.last_cursor.as_ref().is_none_or(|(key, request)| {
                    key != &next.cursor
                        || next.cursor_request != 0 && next.cursor_request != *request
                }))
    }

    pub(crate) fn range_token(&self, field: &Field, focus: u64) -> Option<String> {
        let (min, max, step) = crate::input::Adjustment::scale(field)?;
        Some(format!(
            "{}:{}:{}:{}:{}:{}:{}:{:?}:{}:{}:{}",
            focus,
            field.control_generation,
            field.live_range,
            if field.live_range {
                0
            } else {
                self.page.revision
            },
            min,
            max,
            step,
            self.page.style,
            self.page.id.len(),
            self.page.id,
            field.key
        ))
    }

    pub(crate) fn range_intent(&self, token: &str) -> Option<i32> {
        self.range
            .as_ref()
            .filter(|range| range.token == token)
            .map(|range| range.value)
    }

    pub(crate) fn set_range_intent(&mut self, token: String, value: i32, sequence: Option<u64>) {
        self.range = Some(RangeIntent {
            token,
            value,
            sequence,
        });
    }

    pub(crate) fn acknowledge_range(&mut self, sequence: u64) {
        if self
            .range
            .as_ref()
            .is_some_and(|range| range.sequence == Some(sequence))
        {
            self.range = None;
        }
    }

    pub(crate) fn reset_range(&mut self) {
        self.range = None;
    }

    /// Keep the input buffer only for the same opted-in, non-sensitive
    /// control and the same original value. A refreshed capability is
    /// still needed for submission.
    pub fn renewed_edit(&self, next: Option<&Page>, key: &str, revision: u64) -> Option<u64> {
        let next = next?;
        (self.page.revision == revision && self.page.preserves_edit(next, key))
            .then_some(next.revision)
    }
    pub fn new(page: Page) -> Self {
        let mut v = Self::default();
        v.replace(page);
        v
    }
    pub(crate) fn can_park(&self) -> bool {
        let page = &self.page;
        !self.private_controls
            && (!page.dialog()
                || page.style != Style::Confirm && page.management_navigation.is_some())
    }

    /// Copy the painted content and scroll position only. No editor, press,
    /// range transaction or usable submission revision belongs to a backdrop.
    pub(super) fn backdrop(&self) -> Self {
        let mut page = self.page.clone();
        page.revision = 0;
        page.fields.extend(self.footer.iter().cloned());
        let mut copy = Self {
            viewport: self.viewport,
            ..Self::default()
        };
        copy.replace(page);
        copy.index = self.index;
        // Flow derives the first visible row from this exact position. An
        // initial row bookmark would snap a partial scroll to a row boundary.
        copy.flow.scroll = self.flow.scroll;
        copy
    }

    /// Suspend a page while a picker owns the screen. Footer commands must
    /// survive this round trip just like the editable fields.
    pub fn into_page(mut self) -> Page {
        self.page.fields.append(&mut self.footer);
        self.page
    }
    pub(crate) fn keeps_scroll_layout(&self, next: &Page) -> bool {
        let old = &self.page;
        let (width, compact, hide_title) = self.viewport.unwrap_or((960., false, false));
        let has_buttons = next.dialog()
            && next.style != Style::Menu
            && next.fields.iter().any(|f| {
                f.footer
                    .is_some_and(|hint| matches!(hint.nav, Nav::B | Nav::Y))
            });
        if old.id != next.id
            || old.style != next.style
            || old.capacity.is_some() != next.capacity.is_some()
            || (old.capacity.is_some() && old.note.is_empty() != next.note.is_empty())
            || self.has_new_cursor(next)
            || old.art.is_empty() != next.art.is_empty()
            || (old.error.is_empty() && old.progress.is_empty())
                != (next.error.is_empty() && next.progress.is_empty())
            || has_buttons != self.has_buttons()
            || Metrics::new(old, width, compact, hide_title)
                != Metrics::new(next, width, compact, hide_title)
            || (old.style == Style::Reader && (old.title != next.title || old.body != next.body))
            || (old.style == Style::Feed
                && (old.notice_expanded != next.notice_expanded || old.body != next.body))
        {
            return false;
        }
        let mut start_row = false;
        let next_rows = next.fields.iter().filter_map(|field| {
            if field.footer.is_some() {
                start_row |= !field.inline;
                return None;
            }
            let inline = field.inline && !start_row;
            start_row = false;
            Some((&field.key, inline, field.section.is_empty(), field.span))
        });
        old.fields
            .iter()
            .map(|f| (&f.key, f.inline, f.section.is_empty(), f.span))
            .eq(next_rows)
    }

    pub(crate) fn anchor(&self) -> Option<f32> {
        self.flow.row_y(self.index).map(|y| y - self.flow.scroll)
    }
    pub(crate) fn restore_anchor(&mut self, offset: f32) {
        if let Some(y) = self.flow.row_y(self.index) {
            self.flow.scroll = (y - offset).max(0.);
        }
    }
    fn neighbor(&self, page: &Page) -> Option<usize> {
        let remaining: HashMap<_, _> = page
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| (&field.key, index))
            .collect();
        let old = &self.page.fields;
        old.iter()
            .skip(self.index + 1)
            .chain(old.iter().take(self.index).rev())
            .find_map(|field| remaining.get(&field.key).copied())
    }
    pub fn replace(&mut self, mut page: Page) {
        if self
            .range
            .as_ref()
            .is_some_and(|range| range.sequence.is_none())
        {
            self.range = None;
        }
        let same = self.page.same_sheet(&page);
        if !same {
            self.touched = false;
            self.waiting = None;
            self.code = None;
        }
        let locate = self.has_new_cursor(&page);
        if !same {
            self.last_cursor = None;
        }
        if locate {
            self.last_cursor = Some((page.cursor.clone(), page.cursor_request));
        }
        // Reject collisions before splitting ordinary rows and footer actions.
        let mut seen = HashMap::with_capacity(page.fields.len());
        let mut ambiguous = Vec::new();
        // Evaluate before splitting footer actions. A category preview can
        // also contain controls absent from the active sheet.
        let private =
            |f: &Field| f.access_code() || matches!(f.control, Control::Text { secret: true, .. });
        self.private_controls = page
            .settings
            .iter()
            .flat_map(|s| &s.categories)
            .flat_map(|(_, fields)| fields)
            .any(private);
        for (i, field) in page.fields.iter().enumerate() {
            self.private_controls |= private(field);
            if let Some(previous) = seen.insert(&field.key, i) {
                ambiguous.extend([previous, i]);
            }
        }
        if !ambiguous.is_empty() {
            eprintln!("wdeck-ui: duplicate field keys in page");
            for i in ambiguous {
                page.fields[i].disabled = true;
            }
        }
        if !page.valid_layout()
            || page.style == Style::Appearance
                && !page.fields.iter().any(|f| {
                    f.footer.is_none() && !f.disabled && matches!(f.control, Control::Color(_))
                })
        {
            eprintln!("wdeck-ui: invalid field layout");
            page.primary_fields.clear();
            page.fields.clear();
        }
        if !page.primary_fields.is_empty() {
            page.fields.sort_by_key(|f| {
                page.primary_fields
                    .iter()
                    .position(|k| *k == f.key)
                    .unwrap_or(usize::MAX)
            });
        }
        crate::curve::Editor::replace(&mut self.editor, &self.page, &page);
        let mut start_row = false;
        let footer: Vec<_> = page
            .fields
            .extract_if(.., |f| {
                if f.footer.is_some() {
                    start_row |= !f.inline;
                    true
                } else {
                    if start_row {
                        f.inline = false;
                        start_row = false;
                    }
                    false
                }
            })
            .collect();
        // A double click or second button press must not approve a newly
        // presented destructive action. Refreshes of the same action keep
        // the existing deadline.
        let new_dialog = !same
            || self.footer != footer
            || (page.dialog()
                && (page.title != self.page.title
                    || page.note != self.page.note
                    || page.fields != self.page.fields));
        if new_dialog || self.install_action() && self.page.revision != page.revision {
            self.button = None;
            self.guard_until = Some(Instant::now() + DOUBLE_PRESS);
        }
        self.footer = footer;
        let binding_changed = binding::is_picker(&page.id)
            && (!same
                || page.title != self.page.title
                || binding::selected_tab(&page) != binding::selected_tab(&self.page));
        // Action names are local to the expanded notice. A newly opened
        // header must not inherit e.g. action 0 from another sender.
        let notice_target = if locate {
            None
        } else {
            crate::notice::focus_target(&self.page, self.index, &page)
        };
        let retain = same && !locate && !binding_changed && notice_target.is_none();
        if page.is_download_list() {
            if !retain || self.page.fields.is_empty() && !page.fields.is_empty() {
                self.button = None;
            }
            if page.fields.is_empty() && self.button.is_none() {
                self.button = Some(Nav::New);
            }
        }
        let key = if let Some(header) = notice_target {
            header
        } else if retain {
            self.page
                .fields
                .get(self.index)
                .map(|f| f.key.as_str())
                .unwrap_or_default()
        } else {
            &page.cursor
        };
        let anchor = retain.then(|| self.anchor()).flatten();
        self.index = page
            .fields
            .iter()
            .position(|f| f.key == key)
            .unwrap_or_else(|| {
                if binding_changed {
                    page.fields
                        .iter()
                        .position(|f| binding::is_target(f) && f.value == "selected" && !f.disabled)
                        .or_else(|| {
                            page.fields
                                .iter()
                                .position(|f| binding::is_target(f) && !f.disabled)
                        })
                        .unwrap_or_default()
                } else if retain {
                    self.neighbor(&page).unwrap_or_default()
                } else {
                    0
                }
            });
        if !same || binding_changed {
            self.offset = 0;
            self.flow = Flow::default();
        } else if page.style == Style::Feed && !retain {
            self.flow.follow_focus();
        }
        let (width, compact, hide_title) = self.viewport.unwrap_or((960., false, false));
        let mut metrics = Metrics::new(&page, width, compact, hide_title);
        if metrics.theme_preview && self.index == 0 {
            self.index = page
                .fields
                .iter()
                .enumerate()
                .filter(|(_, f)| matches!(f.control, Control::Color(_)) && !f.disabled)
                .min_by_key(|(_, f)| f.value != "selected")
                .map_or(0, |(i, _)| i);
        }
        if same && page.style == Style::Feed && self.page.notice_expanded == page.notice_expanded {
            metrics.notice_body_height = self.flow.metrics.notice_body_height;
        }
        self.flow.build(&page, metrics);
        self.index = self.flow.notice_target(self.index);
        if let Some(offset) = anchor {
            self.restore_anchor(offset);
        }
        if !same || page.list.is_none() {
            self.order = None;
        }
        if let Some(list) = &page.list {
            self.order
                .get_or_insert_with(Default::default)
                .load(&page, list);
        }
        if !same
            || self.page.capacity != page.capacity
            || (page.capacity.is_some()
                && (self.page.fields != page.fields
                    || self.page.note.is_empty() != page.note.is_empty()))
        {
            self.capacity = capacity::Layout::default();
        }
        self.page = page;
        let cancel_requested = new_dialog
            && self
                .footer(Nav::B)
                .is_some_and(|(field, _)| field.key == self.page.cursor);
        if self.has_buttons()
            && self.button.is_none()
            && (self.page.fields.is_empty() || cancel_requested)
        {
            self.button = Some(Nav::B);
        }
    }
    pub(crate) fn has_buttons(&self) -> bool {
        self.page.dialog()
            && self.page.style != Style::Menu
            && (self.footer(Nav::Y).is_some() || self.footer(Nav::B).is_some())
    }
    fn buttons(&self) -> Vec<crate::Hint> {
        if !self.has_buttons() {
            return vec![];
        }
        let mut items = vec![];
        for nav in [Nav::B, Nav::Y] {
            if let Some((f, tone)) = self.footer(nav) {
                items.push(crate::field_hint(nav, f, tone));
            } else if nav == Nav::B {
                items.push(crate::hint(nav, "取消", Emphasis::Normal, false));
            }
        }
        items
    }
    pub(crate) fn focused_button(&self) -> Option<Nav> {
        self.button
    }
    // Ordinary Back stays bound without a sidebar prompt. Menus present
    // paired cancel/confirm actions here, other dialogs use their own buttons.
    pub(crate) fn sidebar_hint(&self, nav: Nav) -> bool {
        nav != Nav::B || self.page.style == Style::Menu && self.footer(Nav::Y).is_some()
    }
    pub(crate) fn has_sidebar_footer_actions(&self) -> bool {
        self.footer.iter().any(|f| {
            f.footer
                .is_some_and(|a| a.show_hint && self.sidebar_hint(a.nav))
        })
    }
    pub(crate) fn footer(&self, nav: Nav) -> Option<(&Field, Emphasis)> {
        let mut fields = self.footer.iter().filter_map(|field| {
            let hint = field.footer?;
            (hint.nav == nav).then_some((field, hint.emphasis))
        });
        let (field, emphasis) = fields.next()?;
        (fields.next().is_none() && field.control.is_button()).then_some((field, emphasis))
    }
    pub(crate) fn install_action(&self) -> bool {
        self.footer(Nav::Y)
            .is_some_and(|(f, tone)| f.key == "patch.install" && tone == Emphasis::Danger)
    }
    pub(crate) fn rearm_install(&mut self) {
        if self.install_action() {
            self.guard_until = Some(Instant::now() + DOUBLE_PRESS);
        }
    }
    pub(crate) fn footer_command(
        &self,
        nav: Nav,
        now: Instant,
        fresh_y: bool,
    ) -> Option<(u64, String)> {
        let (field, emphasis) = self.footer(nav)?;
        if !field.checked("")
            || (matches!(emphasis, Emphasis::Warning | Emphasis::Danger)
                && !(nav == Nav::Y && fresh_y)
                && self.guard_until.is_some_and(|deadline| now < deadline))
        {
            return None;
        }
        Some((self.page.revision, field.key.clone()))
    }
    pub(crate) fn candidate_text(&self, field: &Field) -> bool {
        field.candidate_text
            && !field.disabled
            && matches!(field.control, Control::Text { secret: false, .. })
    }

    pub(crate) fn text_candidates(&self, field: &Field) -> bool {
        self.candidate_text(field) && self.page.candidate_action(&field.details)
    }

    pub fn field(&self) -> Option<&Field> {
        if self.button.is_some()
            || self.flow.reading()
            || self.flow.hidden_notice_target(self.index)
        {
            return None;
        }
        self.page.fields.get(self.index)
    }
    pub(crate) fn header_back(&self) -> &str {
        match self.footer(Nav::B) {
            Some((field, _))
                if field.key == "layout.back"
                    && field.checked("")
                    && field.footer.is_some_and(|hint| !hint.show_hint) =>
            {
                &field.label
            }
            None if self.page.device_map.is_some() && self.page.id == "layout.editor" => "返回",
            _ => "",
        }
    }
    pub fn locate(&mut self, key: &str) -> bool {
        if let Some(i) = self.page.fields.iter().position(|f| f.key == key) {
            if self.flow.notice_header(i) || i == 0 && self.flow.metrics.theme_preview {
                return false;
            }
            self.flow.follow_row(i);
            self.button = None;
            self.index = i;
            if let Some(order) = &mut self.order {
                order.reveal(i);
            }
            true
        } else {
            false
        }
    }
    pub fn has_siblings(&self) -> bool {
        self.flow.siblings(self.index)
    }
    pub fn pan(&mut self, dy: f32, dragging: bool) -> bool {
        let before = self.flow.scroll;
        if !self.page.fields.is_empty() || self.page.style == Style::Reader {
            self.button = None;
        } else if !self.flow.reading() {
            return false;
        }
        self.index = self.flow.pan(self.index, dy, dragging);
        self.flow.scroll != before
    }
    pub fn step(&mut self, nav: Nav) -> bool {
        if self.page.is_download_list() {
            let old = self.button;
            if old.is_some() {
                match nav {
                    Nav::Down if !self.page.fields.is_empty() => self.button = None,
                    Nav::Left => self.button = Some(Nav::New),
                    Nav::Right => self.button = Some(Nav::Select),
                    _ => {}
                }
                return self.button != old;
            }
            if nav == Nav::Up && self.index == 0 {
                self.button = Some(Nav::New);
                return true;
            }
        }
        if nav == Nav::Lt && self.page.style == Style::Reader {
            self.index = 0;
        }
        if self.flow.read_step(self.index, nav) {
            return true;
        }
        if self.has_buttons() {
            self.flow.follow_focus();
            if let Some(old) = self.button {
                match nav {
                    Nav::Up | Nav::Lt if !self.page.fields.is_empty() => {
                        self.button = None;
                        if nav == Nav::Lt {
                            self.index = 0;
                        }
                    }
                    Nav::Left => self.button = Some(Nav::B),
                    Nav::Right if self.footer(Nav::Y).is_some_and(|(f, _)| !f.disabled) => {
                        self.button = Some(Nav::Y)
                    }
                    _ => {}
                }
                return self.button != Some(old);
            }
            if nav == Nav::Down && self.flow.target(self.index, nav) == self.index {
                self.button = Some(Nav::B);
                return true;
            }
        }
        let old = self.index;
        self.index = self.flow.target(old, nav);
        if !self.page.primary_fields.is_empty()
            || self
                .page
                .fields
                .get(self.index)
                .is_some_and(Field::access_code)
        {
            while self.index != old && self.page.fields[self.index].disabled {
                let direction = if nav == Nav::Right { Nav::Down } else { nav };
                let next = self.flow.target(self.index, direction);
                if next == self.index {
                    self.index = old;
                    break;
                }
                self.index = next;
            }
        }
        if nav == Nav::Up && self.index < old {
            self.flow.follow_row(self.index);
        } else if self.index != old || nav == Nav::Lt || self.page.style != Style::Feed {
            self.flow.follow_focus();
        }
        self.index != old
    }
    pub(crate) fn render(
        &mut self,
        cache: &mut Cache,
        w: &Deck,
        compact: bool,
        focus: bool,
        input_epoch: u64,
    ) -> SheetData {
        self.render_pane(cache, w, compact, focus, input_epoch, Pane::Main)
    }
    pub(crate) fn render_pane(
        &mut self,
        cache: &mut Cache,
        w: &Deck,
        compact: bool,
        focus: bool,
        input_epoch: u64,
        pane: Pane,
    ) -> SheetData {
        let detail = matches!(pane, Pane::Detail);
        if let Some(order) = &mut self.order {
            return order.render(&self.page, self.index, cache, w);
        }
        let p = &self.page;
        let scale = w.window().scale_factor().max(1.);
        if let Some(address) = p.connection_code().filter(|f| !f.value.is_empty()) {
            let pixels =
                (150. * w.global::<crate::Palette>().get_u() * scale).clamp(64., 1024.) as u32;
            if self
                .code
                .as_ref()
                .is_none_or(|(text, size, _)| *size != pixels || *text != address.value)
            {
                let code = crate::share::qr(&address.value, pixels)
                    .map(slint::Image::from_rgb8)
                    .unwrap_or_default();
                self.code = Some((address.value.clone(), pixels, code));
            }
        } else {
            self.code = None;
        }
        let width = if self.picker.is_some() {
            w.get_picker_width()
        } else if detail {
            w.get_detail_width()
        } else if w.get_show_detail() && !p.dialog() && self.choice.is_none() {
            w.get_view_w() - w.get_detail_width()
        } else if compact && p.floating_reader() {
            w.get_notice_width()
        } else if compact {
            w.get_sidebar_width()
        } else if p.id == "settings.categories" {
            w.get_category_width()
        } else if (p.settings.is_some() || p.layout_library.is_some())
            && w.get_settings_page()
            && w.get_settings_wide()
        {
            w.get_view_w() - w.get_category_width()
        } else {
            w.get_view_w()
        };
        let dropdown = self.choice.is_some();
        let hide_title = self.picker.is_some()
            || dropdown
            || p.style == Style::ControlDetail
            || p.tabs
            || !p.dialog()
                && (w.get_subpage() || (compact && p.shelf_root() && p.style != Style::Quick));
        self.viewport = Some((width, compact, hide_title));
        let mut metrics = Metrics::new(p, width, compact, hide_title);
        if p.game_preview.is_some() && metrics.inset > 0. && w.get_view_h() > width * 0.75 {
            // Very tall windows can stack the preview without hiding the first row.
            metrics.inset = 0.;
            metrics.head += 318.;
        }
        if dropdown {
            metrics.height = 42.;
            metrics.gap = 5.;
            metrics.pad = 12.;
        }
        let expanded = p.style == Style::Feed && !p.notice_expanded.is_empty();
        let notice_thumbnail = if expanded {
            cache.get(&p.notice_thumbnail, Size::Thumbnail)
        } else {
            Default::default()
        };
        if p.style == Style::Confirm && p.fields.is_empty() && !p.note.is_empty() {
            w.set_note_padding(metrics.pad);
            if w.get_measure_note().as_str() != p.note {
                w.set_measure_note(p.note.as_str().into());
            }
            metrics.measure_confirmation(w.get_note_height().ceil());
        } else if p.style == Style::Reader || expanded {
            w.set_measure_width(width - 2. * metrics.pad);
            if w.get_measure_body().as_str() != p.body {
                w.set_measure_body(p.body.as_str().into());
            }
            if expanded {
                w.set_measure_picture(notice_thumbnail.size().width > 0);
                metrics.notice_body_height = w.get_notice_body_height().ceil();
            } else {
                w.set_measure_title(p.title.as_str().into());
                metrics.head = w.get_document_height().ceil();
            }
        }
        let height = if self.picker.is_some() {
            w.get_picker_height()
        } else if dropdown {
            w.get_dropdown_h()
        } else if p.dialog() {
            (if self.has_buttons() {
                w.get_full_h()
            } else {
                w.get_dialog_h()
            }) - 24.
        } else if compact && p.floating_reader() {
            w.get_notice_view_height()
        } else if compact {
            w.get_sidebar_view_height()
        } else {
            w.get_view_h()
        };
        let buttons = self.buttons();
        let button_height = if buttons.is_empty() { 0. } else { 70. };
        let message = if p.error.is_empty() {
            &p.progress
        } else {
            &p.error
        };
        let footer = if message.is_empty() { 0. } else { 36. };
        let capacity = p.capacity.as_ref().map_or_else(Default::default, |data| {
            self.capacity.update(
                data,
                &p.fields,
                width - 2. * metrics.pad,
                height - footer - button_height,
                !p.note.is_empty(),
            )
        });
        let content = height - footer - button_height - capacity.header - capacity.note_height;
        metrics.measure_primary(p, content - metrics.fixed);
        let view = content - metrics.fixed;
        if self.flow.metrics != metrics {
            let anchor = self.flow.row_y(self.index).map(|y| y - self.flow.scroll);
            self.flow.build(p, metrics);
            if let (Some(y), Some(offset)) = (self.flow.row_y(self.index), anchor) {
                self.flow.scroll = (y - offset).max(0.);
            }
        }
        let (window, ease) = self.flow.reveal(self.index, &mut self.offset, view);
        let preview = p
            .game_preview
            .as_ref()
            .map_or_else(Default::default, |game| {
                let (logo, shade) =
                    cache.game_logo("", &game.art.logo, w.global::<crate::Palette>().get_light());
                PreviewView {
                    visible: true,
                    tile: Cover {
                        title: game.title.as_str().into(),
                        platform: game.platform.as_str().into(),
                        pix: cache.get(&game.art.cover, Size::Cover),
                        icon: cache.get(&game.art.icon, Size::Icon),
                        ..Default::default()
                    },
                    hero: cache.backdrop(&game.art).unwrap_or_default(),
                    logo,
                    shade,
                }
            });
        let rows = &self.flow.rows[window];
        let offset = rows.first().map_or(0, |r| r.fields.start);
        // Keep pointer capture when a field refresh or a scroll changes rows.
        let previous = if self.picker.is_some() {
            w.get_picker_data()
        } else if detail {
            w.get_detail_data()
        } else if p.id == "settings.categories" {
            w.get_category_data()
        } else if dropdown {
            w.get_dropdown_data()
        } else if p.dialog() {
            w.get_dialog_data()
        } else {
            let previous = w.get_data();
            if compact
                && matches!(
                    (previous.style.as_str(), p.style),
                    ("controlcenter", Style::ControlDetail)
                        | ("controldetail", Style::ControlCenter)
                )
            {
                // Swap the two existing models. An outgoing sheet stays
                // paintable during the transition, never interactive.
                let other = w.get_previous_control();
                w.set_previous_control(previous);
                other
            } else {
                if compact
                    && !matches!(p.style, Style::ControlCenter | Style::ControlDetail)
                    && !w.get_previous_control().style.is_empty()
                {
                    w.set_previous_control(Default::default());
                }
                previous
            }
        };
        let curve = self
            .editor
            .as_mut()
            .map(|e| e.render(p, metrics, previous.curve))
            .unwrap_or_default();
        let mut lines = previous.lines;
        use slint::Model as _;
        let mut rail = previous.rail;
        if metrics.rail_len() > 0 || rail.row_count() > 0 {
            let sources = p.fields[..metrics.rail_len()]
                .iter()
                .enumerate()
                .map(|(i, field)| {
                    let mut item = line(field, cache);
                    if i == 0 && matches!(field.control, Control::Text { secret: false, .. }) {
                        item.value = field.value.as_str().into();
                    }
                    item
                })
                .collect();
            sync_rows(rail.clone(), sources, |updated| rail = updated);
        }
        let mut actions = previous.buttons;
        if !buttons.is_empty() || actions.row_count() > 0 {
            sync_rows(actions.clone(), buttons, |updated| actions = updated);
        }
        let mut ranges = false;
        let mut build = |row: &crate::layout::Row, column: usize, i: usize| {
            let field = &p.fields[i];
            let mut item = if let Some(token) = self.range_token(field, input_epoch) {
                ranges = true;
                let intent = self
                    .range_intent(&token)
                    .or_else(|| self.editor.as_ref()?.range(i, field));
                let mut item = image_line(field, cache, Size::Icon, intent);
                item.range_token = token.into();
                item.live_range = field.live_range;
                item.phased = field.range_edit.is_some();
                item
            } else if p.style == Style::ControlCenter
                && !matches!(field.control, Control::Range { .. })
            {
                control_card(field, cache, false)
            } else if row.image {
                image_line(field, cache, Size::Cover, None)
            } else {
                line(field, cache)
            };
            if p.style == Style::Feed && crate::notice::header(&field.key) {
                item.kind = "notice".into();
            }
            if let (Some(mode), Control::Toggle(_)) = (self.picker, &field.control) {
                item.kind = if mode == wdeck_protocol::PatchMode::Members {
                    "check"
                } else {
                    "pick"
                }
                .into();
            }
            if field.access_code() {
                item.kind = "access-code".into();
                if let Some((_, _, image)) = &self.code {
                    item.pix = image.clone();
                    item.fraction = scale;
                }
            }
            item.candidate_text = field.candidate_text
                && matches!(field.control, Control::Text { secret: false, .. });
            if (p.metadata_editor || field.candidate_text)
                && matches!(field.control, Control::Text { secret: false, .. })
            {
                item.value = field.value.as_str().into();
                if field.candidate_text {
                    item.details = self.text_candidates(field);
                }
            }
            if item.value.is_empty() {
                if let Some(size) = self.capacity.size(i) {
                    item.value = size.clone();
                }
            }
            item.section = field.section.as_str().into();
            if p.id == "layout.instruction" && row.fields.len() == 4 {
                item.kind = "direction".into();
            }
            item.column = column as i32;
            item.columns = if row.image
                || p.style == Style::Tiles
                || p.style == Style::ControlCenter && field.span < 2
            {
                metrics.columns
            } else {
                row.fields.len()
            } as i32;
            item.top = row.y;
            item.height = row.height;
            if metrics.split > 0. {
                (item.left, item.width) = metrics.column(i);
                item.pinned = i < metrics.primary;
            }
            if let Some(cell) = row.cells.get(column) {
                item.left = cell.left;
                item.width = cell.width;
                item.binding_style = binding::style(field).into();
                item.on = field.value == "selected";
                item.value = if item.on { "" } else { field.value.as_str() }.into();
            }
            item
        };
        if let Pane::Files(target) = pane {
            let source = crate::browser::rows::Source {
                target,
                width,
                height,
                scale: w.global::<crate::Palette>().get_u(),
                metrics,
            };
            lines = crate::browser::rows::sync(lines, source, offset, rows.len(), |index| {
                let row = &rows[index - offset];
                debug_assert_eq!(row.fields, index..index + 1);
                build(row, 0, index)
            });
        } else {
            let mut items = Vec::new();
            for row in rows {
                for (column, i) in row.fields.clone().enumerate() {
                    items.push(build(row, column, i));
                }
            }
            sync_rows(lines.clone(), items, |updated| lines = updated);
        }
        SheetData {
            curve,
            ranges,
            tunable: self.editor.is_some(),
            add_kind: self
                .footer(Nav::New)
                .map(|(f, _)| destination_kind(f.control.navigation()).into())
                .unwrap_or_default(),
            control_header: if p.style == Style::ControlDetail {
                p.fields
                    .first()
                    .map(|f| control_card(f, cache, true))
                    .unwrap_or_default()
            } else {
                Default::default()
            },
            rail,
            source: metrics.source().map_or(0, |i| i as i32),
            preview,
            fixed: metrics.fixed,
            inset: metrics.inset,
            capacity,
            lines,
            gap: metrics.gap,
            pad: metrics.pad,
            head: metrics.head,
            note_height: metrics.note_height,
            hide_title,
            binding: binding::is_picker(&p.id),
            back_label: self.header_back().into(),
            mouse_left: self.flow.mouse.left,
            mouse_top: self.flow.mouse.top,
            mouse_width: self.flow.mouse.width,
            mouse_height: self.flow.mouse.height,
            row_height: metrics.height,
            buttons: actions,
            button_height,
            selected_button: self.button.map_or("", |n| n.name()).into(),
            foot: footer,
            extent: self.flow.extent,
            scroll: self.flow.scroll,
            ease: ease
                && !(expanded && w.get_notice_landing())
                && !self
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.moving_point(self.index)),
            title: p.title.as_str().into(),
            note: p.note.as_str().into(),
            body: if expanded {
                w.get_measure_body()
            } else {
                p.body.as_str().into()
            },
            marked: p.notice_expanded.as_str().into(),
            notice_thumbnail,
            notice_body_top: self.flow.notice_body_top(),
            notice_body_height: metrics.notice_body_height,
            notice_extra: self.flow.notice_extra(),
            image: cache.task_art(
                &p.art,
                p.id.strip_prefix("task.").unwrap_or_default(),
                Size::Detail,
            ),
            logo: cache.get(&p.logo, Size::Detail),
            total: p.fields.len() as i32,
            focus: if focus
                && self.button.is_none()
                && !self.flow.reading()
                && !self.flow.hidden_notice_target(self.index)
            {
                self.index as i32
            } else {
                -1
            },
            offset: offset as i32,
            style: if p.is_download_list() {
                "downloads".into()
            } else {
                format!("{:?}", p.style).to_lowercase().into()
            },
            footer: message.as_str().into(),
            waiting: !p.progress.is_empty() && p.error.is_empty(),
            steps: if let Some(active) = self.editor.as_ref().and_then(|e| e.state.active) {
                crate::model(
                    p.steps
                        .iter()
                        .enumerate()
                        .map(|(i, label)| {
                            if i == active {
                                format!("{label} · 使用中").into()
                            } else {
                                label.as_str().into()
                            }
                        })
                        .collect(),
                )
            } else {
                strings(p.steps.iter().map(String::as_str))
            },
            step: p.step as i32,
            tabs: p.tabs,
            metadata_editor: p.metadata_editor,
            ..Default::default()
        }
    }
}

fn control_card(field: &Field, cache: &mut Cache, expanded: bool) -> Line {
    let actions = ControlActions::new(field, expanded);
    let mut item = line(field, cache);
    item.details = actions.details;
    if !actions.toggle && !actions.action {
        item.kind = "read".into();
    }
    item
}

pub(crate) fn line(f: &Field, cache: &mut Cache) -> Line {
    image_line(f, cache, Size::Icon, None)
}

pub(crate) fn range_sample(f: &Field, intent: Option<i32>) -> crate::RangeSample {
    use wdeck_protocol::{RangeEdit, RangeFormat};
    let Control::Range {
        min, max, value, ..
    } = f.control
    else {
        return Default::default();
    };
    let tick = intent.unwrap_or(value);
    let label = if let Some(RangeEdit::Preview(labels)) = &f.range_edit {
        labels.get(tick as usize).map_or("—", String::as_str).into()
    } else if intent.is_none() && !f.value.is_empty() {
        // An explicit reading (e.g. a powered-off backlight) is not a tick.
        f.value.as_str().into()
    } else {
        match f.range_format {
            Some(RangeFormat::Percent) => format!("{tick}%"),
            Some(RangeFormat::Celsius) => format!("{tick} °C"),
            Some(RangeFormat::Seconds) => format!("{:.1} 秒", f64::from(tick) / 1000.),
            None => tick.to_string(),
        }
        .into()
    };
    crate::RangeSample {
        value: label,
        fraction: ((f64::from(tick) - f64::from(min)) / (f64::from(max) - f64::from(min)).max(1.))
            .clamp(0., 1.) as f32,
    }
}

pub(super) fn destination_kind(target: Option<Navigation>) -> &'static str {
    match target {
        Some(Navigation::Child) => "link",
        Some(Navigation::Jump) => "jump",
        None => "",
    }
}

fn image_line(f: &Field, cache: &mut Cache, image_size: Size, intent: Option<i32>) -> Line {
    let mut out = Line {
        id: f.key.as_str().into(),
        title: f.label.as_str().into(),
        note: if f.disabled && !f.unavailable.is_empty() {
            f.unavailable.as_str().into()
        } else {
            f.detail.as_str().into()
        },
        deferred: f.effect == wdeck_protocol::EffectTime::NextLaunch,
        timestamp: f.timestamp.as_str().into(),
        notice_new: f.notice_new,
        icon: f.icon.as_str().into(),
        value: f.value.as_str().into(),
        primary: f.primary,
        danger: f.danger,
        disabled: f.disabled,
        details: !f.details.is_empty(),
        ..Default::default()
    };
    let ty = match &f.control {
        Control::Action => "action",
        Control::Link | Control::Jump => destination_kind(f.control.navigation()),
        Control::Menu => "menu",
        Control::Read => "read",
        Control::Path => "path",
        Control::Curve(_) => "curve",
        Control::Toggle(x) => {
            out.on = *x;
            "toggle"
        }
        Control::Text { secret, .. } => {
            if *secret {
                out.value = "输入".into();
            } else if f.value.is_empty() {
                out.value = "编辑".into()
            };
            "text"
        }
        Control::Choice { items, index } => {
            out.value = items.get(*index).map_or("—", String::as_str).into();
            "choice"
        }
        Control::Range { .. } => {
            let sample = range_sample(f, intent);
            out.fraction = sample.fraction;
            out.value = sample.value;
            "range"
        }
        Control::Download {
            done,
            total,
            quick,
            quick_navigation,
        } => {
            out.compact_value = quick.as_ref().into();
            out.compact_kind = destination_kind(*quick_navigation).into();
            out.title_tail = f
                .label
                .rsplit_once('.')
                .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 16)
                .map_or("", |(stem, _)| &f.label[stem.len()..])
                .into();
            out.fraction = if *total == 0 {
                -1.
            } else {
                (*done as f32 / *total as f32).min(1.)
            };
            "download"
        }
        Control::Progress { total: 0, .. } => "indeterminate",
        Control::Progress { done, total } => {
            out.fraction = (*done as f32 / *total as f32).min(1.);
            "progress"
        }
        Control::Image(file) => {
            out.pix = cache.get(file, image_size);
            "image"
        }
        Control::Color(n) => {
            out.shade = wdeck_protocol::Theme::display_accent(*n).into();
            out.on = f.value == "selected";
            out.value = "".into();
            "color"
        }
    };
    out.kind = ty.into();
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::{
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        Platform, PointerEventButton, WindowAdapter, WindowEvent,
    };
    use std::{cell::RefCell, rc::Rc};

    pub(super) fn window() -> (Rc<MinimalSoftwareWindow>, Deck) {
        struct Software(Rc<MinimalSoftwareWindow>);
        impl Platform for Software {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        slint::platform::set_platform(Box::new(Software(window.clone()))).unwrap();
        let w = Deck::new().unwrap();
        w.window().set_size(slint::PhysicalSize::new(960, 536));
        w.set_role("settings".into());
        w.set_active(true);
        w.set_page(true);
        w.set_subpage(true);
        w.show().unwrap();
        (window, w)
    }

    #[test]
    fn release_position_offset_native_cancel_and_braking_use_the_pressed_track() {
        use slint::{LogicalPosition, Model};
        let (window, w) = window();
        w.global::<crate::Palette>().set_reduced(true);
        let events = Rc::new(RefCell::new(Vec::new()));
        let recorded = events.clone();
        w.on_amount(move |_, q| recorded.borrow_mut().push(q));
        let mut field = Field::new("value", "").range(0, 100, 1, 50);
        let mut cache = Cache::new();
        let mut pixels = vec![slint::Rgb8Pixel::default(); 960 * 536];
        let mut render = |field: Field| {
            let mut panel = Panel::new(Page::new("page", "").fields([field]));
            let data = panel.render(&mut cache, &w, false, true, 1);
            let row = data.lines.row_data(0).unwrap();
            let y = 60. + data.fixed + row.top + row.height - 11.;
            let span = 960. - (data.pad + 18.) * 2.;
            w.set_data(data);
            window.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, 960);
            });
            (y, span)
        };
        let (y, span) = render(field.clone());
        let button = PointerEventButton::Left;
        let down = |x| {
            w.window().dispatch_event(WindowEvent::PointerPressed {
                position: LogicalPosition::new(x, y),
                button,
            })
        };
        let release = |x| {
            w.window().dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(x, y),
                button,
            })
        };
        down(485.);
        release(485. + span * 0.25);
        assert_eq!(events.borrow().len(), 1);
        assert!((events.borrow()[0] - 0.75).abs() < 0.0001);
        for live in [false, true] {
            field.live_range = live;
            render(field.clone());
            down(480.);
            crate::window::cancel_slider(&w);
            release(840.);
            w.global::<crate::ScrollInput>()
                .set_stopped_surface("sheet".into());
            down(400.);
            release(600.);
            w.global::<crate::ScrollInput>()
                .set_stopped_surface("".into());
            assert_eq!(events.borrow().len(), 1);
        }
        down(300.);
        release(950.);
        assert_eq!(*events.borrow(), vec![0.75, 1.]);
        field.disabled = true;
        render(field);
        down(300.);
        release(950.);
        assert_eq!(events.borrow().len(), 2);
    }

    #[test]
    fn only_live_targets_survive_a_new_revision_and_never_a_changed_scale() {
        let mut panel = Panel::new(Page::new("a", ""));
        let mut field = Field::new("speed", "").range(50, 4000, 50, 500);
        field.control_generation = 9;
        let token = panel.range_token(&field, 2);
        panel.page.revision += 1;
        assert_ne!(token, panel.range_token(&field, 2));
        field.live_range = true;
        let live = panel.range_token(&field, 2);
        panel.page.revision += 1;
        assert_eq!(live, panel.range_token(&field, 2));
        assert_ne!(live, panel.range_token(&field, 3));
        assert_ne!(
            live,
            panel.range_token(&field.clone().range(1, 4000, 1, 500), 2)
        );
        field.control_generation += 1;
        assert_ne!(live, panel.range_token(&field, 2));
        field.disabled = true;
        assert!(panel.range_token(&field, 2).is_none());
    }

    #[test]
    fn held_ranges_derive_text_and_fill_from_the_same_tick() {
        use wdeck_protocol::RangeFormat;
        let light = Field::new("level", "")
            .range(1, 100, 1, 0)
            .range_format(RangeFormat::Percent)
            .value("背光关闭");
        assert_eq!(range_sample(&light, None).value, "背光关闭");
        let held = range_sample(&light, Some(34));
        assert_eq!(held.value, "34%");
        assert_eq!(held.fraction, 1. / 3.);
        let duration = Field::new("duration", "")
            .range(200, 3000, 100, 1000)
            .range_format(RangeFormat::Seconds)
            .deferred();
        assert_eq!(range_sample(&duration, None).value, "1.0 秒");
        assert_eq!(range_sample(&duration, Some(2200)).value, "2.2 秒");
        let simulation = Field::new("temp", "")
            .range(0, 1, 1, 0)
            .preview_ticks(vec!["实时".into(), "50 °C".into()]);
        assert_eq!(range_sample(&simulation, None).value, "实时");
        assert_eq!(range_sample(&simulation, Some(1)).value, "50 °C");
        let inherited = Field::new("speed", "")
            .range(50, 4000, 50, 200)
            .value("继承");
        assert_eq!(range_sample(&inherited, Some(250)).value, "250");
        assert_eq!(range_sample(&inherited, None).value, "继承");
    }

    #[test]
    fn returning_to_the_first_notice_action_preserves_the_end_of_a_long_body() {
        let mut page = Page::new("rail.notices", "").style(Style::Feed);
        page.notice_expanded = "notices.open.a".into();
        page.push(Field::new(&page.notice_expanded, "").action());
        page.push(Field::new("notices.action.0", "").action());
        page.push(Field::new("notices.close", "").action());
        let mut panel = Panel::new(page);
        let mut metrics = Metrics::new(&panel.page, 337., true, true);
        metrics.notice_body_height = 2200.;
        panel.flow.build(&panel.page, metrics);
        let reveal = |panel: &mut Panel| {
            panel.flow.reveal(panel.index, &mut panel.offset, 380.);
        };
        reveal(&mut panel);
        assert!(panel.field().is_none());
        for _ in 0..10 {
            if panel.field().is_some() {
                break;
            }
            assert!(panel.step(Nav::Rt));
            reveal(&mut panel);
        }
        assert_eq!(panel.field().unwrap().key, "notices.action.0");
        assert!(panel.step(Nav::Down));
        reveal(&mut panel);
        assert_eq!(panel.field().unwrap().key, "notices.close");
        let end = panel.flow.scroll;
        assert!(panel.step(Nav::Up));
        reveal(&mut panel);
        assert_eq!(panel.flow.scroll, end);
        assert_eq!(panel.field().unwrap().key, "notices.action.0");
        assert!(panel.locate("notices.action.0"));
        reveal(&mut panel);
        assert_eq!(panel.flow.scroll, end);
        assert!(panel.step(Nav::Up));
        reveal(&mut panel);
        assert!(panel.flow.scroll < end && panel.flow.scroll > 0.);
    }

    #[test]
    fn destinations_survive_value_and_availability_changes() {
        let mut cache = Cache::new();
        let item = Field::new("item", "Item");
        for (field, kind) in [
            (item.clone(), "action"),
            (item.clone().menu(), "menu"),
            (item.clone().child(), "link"),
            (item.clone().jump(), "jump"),
            (item.clone().readonly(), "read"),
        ] {
            for value in ["", "42%", "a long status that competes with the title"] {
                let row = line(&field.clone().value(value).off(true), &mut cache);
                assert_eq!(row.kind.as_str(), kind);
                assert_eq!(row.value.as_str(), value);
                assert!(row.disabled);
            }
        }
        let task = item.download_with_navigation(3, 9, "Locate", Some(Navigation::Jump));
        let row = line(&task, &mut cache);
        assert_eq!(row.kind.as_str(), "download");
        assert_eq!(row.compact_kind.as_str(), "jump");
    }

    #[test]
    fn download_window_is_bounded_and_tracks_the_selection_across_updates() {
        use slint::Model;
        let (_, w) = window();
        let mut cache = Cache::new();
        let tasks = |done| {
            let mut page = Page::download_list("8 MB/s", ["下载中", "已完成"], 1);
            page.fields.extend((0..200).map(|id| {
                Field::new(id.to_string(), format!("资料包 {id}.zip")).download(done, 100, "定位")
            }));
            page
        };
        let mut panel = Panel::new(tasks(42));
        assert!(panel.locate("100"));
        let first = panel.render(&mut cache, &w, false, true, 1);
        assert!(first.lines.row_count() < 20);
        assert_eq!(first.total, 200);
        let scroll = first.scroll;
        let offset = first.offset;
        let row = first.lines.row_data((100 - offset) as usize).unwrap();
        assert_eq!(row.title_tail.as_str(), ".zip");
        assert_eq!(row.fraction, 0.42);
        w.set_data(first.clone());
        let update = tasks(65);
        assert!(panel.keeps_scroll_layout(&update));
        panel.replace(update);
        let next = panel.render(&mut cache, &w, false, true, 1);
        assert_eq!(
            (next.focus, next.offset, next.scroll),
            (100, offset, scroll)
        );
        assert_eq!(first.lines, next.lines);
        let row = next.lines.row_data((100 - offset) as usize).unwrap();
        assert_eq!(row.fraction, 0.65);
        let mut page = tasks(80);
        page.fields.retain(|f| f.key != "100");
        panel.replace(page);
        assert_eq!(panel.field().unwrap().key, "101");
        panel.locate("199");
        let mut page = tasks(85);
        page.fields.retain(|f| f.key != "199");
        panel.replace(page);
        assert_eq!(panel.field().unwrap().key, "198");
    }

    #[test]
    fn download_header_does_not_steal_a_row_or_follow_stale_shortcuts() {
        let list = || Page::download_list("", ["下载中", "已完成"], 0);
        let mut panel = Panel::new(list());
        assert_eq!(panel.focused_button(), Some(Nav::New));
        assert!(panel.step(Nav::Right));
        panel.replace(list());
        assert_eq!(panel.focused_button(), Some(Nav::Select));
        let mut page = list();
        let task = Field::new("task", "实时记录").download(3, 0, "");
        let item = line(&task, &mut Cache::new());
        assert!(item.fraction < 0. && item.compact_value.is_empty());
        page.push(task);
        panel.replace(page.clone());
        assert_eq!(panel.field().unwrap().key, "task");
        assert!(panel.step(Nav::Up));
        assert!(panel.step(Nav::Right));
        panel.replace(page.clone());
        assert_eq!(panel.focused_button(), Some(Nav::Select));
        page.cursor = "task".into();
        page.cursor_request = 1;
        panel.replace(page);
        assert_eq!(panel.field().unwrap().key, "task");
        panel.replace(list());
        assert_eq!(panel.focused_button(), Some(Nav::New));
    }

    #[test]
    fn progress_without_a_total_uses_an_activity_meter() {
        let mut cache = Cache::new();
        let mut field = Field::new("installing", "正在安装");
        field.control = Control::Progress { done: 0, total: 0 };
        let activity = line(&field, &mut cache);
        assert_eq!(activity.kind.as_str(), "indeterminate");
        assert!(activity.value.is_empty());

        field.control = Control::Progress { done: 3, total: 4 };
        let measured = line(&field, &mut cache);
        assert_eq!(measured.kind.as_str(), "progress");
        assert_eq!(measured.fraction, 0.75);
    }
    #[test]
    fn shortcuts_and_dialog_buttons_follow_the_declared_destination() {
        let field = Field::new("add", "添加");
        for (field, kind) in [
            (field.clone().action(), ""),
            (field.clone().child(), "link"),
            (field.jump().off(true), "jump"),
        ] {
            let shortcut = crate::field_hint(Nav::Lt, &field, Emphasis::Normal);
            assert_eq!(shortcut.kind, kind);
            assert_eq!(shortcut.disabled, field.disabled);
            let page = Page::new("dialog", "选择")
                .style(Style::Dialog)
                .fields([field.footer(Nav::Y, Emphasis::Primary)]);
            let buttons = Panel::new(page).buttons();
            assert_eq!(buttons.len(), 2);
            assert!(buttons[0].kind.is_empty());
            assert_eq!(buttons[1].kind, kind);
            assert_eq!(buttons[1].disabled, shortcut.disabled);
        }
    }

    fn side(key: &str, nav: Nav, tone: Emphasis) -> Field {
        Field::new(key, key).action().footer(nav, tone)
    }

    #[test]
    fn sidebar_hides_plain_back_but_keeps_the_command_and_paired_confirmation() {
        let mut menu = Page::new("wireless", "").style(Style::Menu);
        menu.push(Field::new("close", "返回").cancel());
        let mut panel = Panel::new(menu.clone());
        assert!(!panel.has_sidebar_footer_actions());
        assert!(!panel.sidebar_hint(Nav::B));
        assert_eq!(
            panel.footer_command(Nav::B, Instant::now(), false),
            Some((menu.revision, "close".into()))
        );
        menu.push(Field::new("apply", "确认").confirm(Emphasis::Warning));
        panel.replace(menu);
        assert!(panel.sidebar_hint(Nav::B));
        assert!(panel.has_sidebar_footer_actions());
    }

    #[test]
    fn footer_commands_are_not_rows_and_survive_picker_round_trip() {
        let mut page = Page::new("draft", "导入").style(Style::Wizard);
        page.revision = 7;
        page.row([
            Field::new("pick", "选择").action(),
            Field::new("more", "选项"),
        ]);
        page.row([
            side("next", Nav::Y, Emphasis::Primary),
            side("prev", Nav::X, Emphasis::Normal),
            Field::new("close", "取消").action(),
        ]);
        let mut p = Panel::new(page);
        assert_eq!(p.page.fields.len(), 3);
        assert!(p.has_sidebar_footer_actions());
        assert!(!p.locate("next") && !p.locate("prev"));
        assert!(p.step(Nav::Right));
        assert!(p.step(Nav::Down));
        assert_eq!(p.field().unwrap().key, "close");
        assert!(!p.has_siblings());
        let p = Panel::new(p.into_page());
        for (nav, key) in [(Nav::X, "prev"), (Nav::Y, "next")] {
            assert_eq!(
                p.footer_command(nav, Instant::now(), false),
                Some((7, key.into()))
            );
        }
        assert_eq!(p.footer_command(Nav::A, Instant::now(), false), None);
    }

    #[test]
    fn scroll_survives_live_values_but_stops_when_row_geometry_changes() {
        let mut page = Page::new("settings", "Settings")
            .fields([Field::new("volume", "Volume").range(0, 100, 1, 30)]);
        page.progress = "Loading".into();
        let panel = Panel::new(page.clone());
        page.revision += 1;
        page.title = "Audio".into();
        page.progress = "Refreshing".into();
        page.fields[0] = Field::new("volume", "Master volume").range(0, 100, 1, 50);
        assert!(panel.keeps_scroll_layout(&page));

        page.fields[0].section = "Device".into();
        assert!(!panel.keeps_scroll_layout(&page));
        page.fields[0].section.clear();
        page.progress.clear();
        assert!(!panel.keeps_scroll_layout(&page));
        page.progress = "Refreshing".into();
        page.id = "another-page".into();
        assert!(!panel.keeps_scroll_layout(&page));
    }

    #[test]
    fn disabled_and_ambiguous_shortcuts_cannot_submit() {
        let next = side("next", Nav::Y, Emphasis::Primary);
        let page = Page::new("draft", "").fields([next.clone().off(true)]);
        let mut p = Panel::new(page);
        assert!(p.footer(Nav::Y).unwrap().0.disabled);
        assert!(p.field().is_none());
        assert!(!p.step(Nav::Down));
        assert_eq!(p.footer_command(Nav::Y, Instant::now(), false), None);
        p.replace(Page::new("draft", "").fields([next, side("other", Nav::Y, Emphasis::Danger)]));
        assert!(p.footer(Nav::Y).is_none());
    }

    #[test]
    fn explicit_cancel_cursor_keeps_destructive_path_review_on_cancel() {
        let mut page = Page::new("confirm", "卸载").style(Style::Confirm).fields([
            Field::new("back", "取消").cancel(),
            Field::new("yes", "卸载").confirm(Emphasis::Danger),
        ]);
        page.path(
            "root",
            "安装目录",
            std::path::Path::new("/Games/VN/Example"),
        );
        page.cursor = "back".into();
        let mut panel = Panel::new(page.clone());
        assert_eq!(panel.focused_button(), Some(Nav::B));
        assert!(panel.step(Nav::Up));
        assert_eq!(panel.field().unwrap().key, "root-0");
        panel.replace(page);
        assert_eq!(panel.focused_button(), None);
    }

    #[test]
    fn long_confirmation_scrolls_without_moving_the_cancel_button() {
        let page = Page::new("confirm", "关闭？")
            .note("游戏管理 · 星海")
            .style(Style::Confirm)
            .fields([Field::new("close", "关闭").confirm(Emphasis::Warning)]);
        let mut panel = Panel::new(page);
        let mut metrics = Metrics::new(&panel.page, 466., false, false);
        let head = metrics.head;
        metrics.measure_confirmation(22.);
        assert_eq!(metrics.head, head);
        metrics.measure_confirmation(820.);
        panel.flow.build(&panel.page, metrics);
        panel.flow.reveal(0, &mut panel.offset, 420.);
        assert!(panel.step(Nav::Down));
        assert!(panel.pan(100., true));
        assert_eq!(panel.focused_button(), Some(Nav::B));
        panel.flow.reveal(0, &mut panel.offset, 420.);
        assert!(panel.flow.scroll > 100.);
        assert!(panel.step(Nav::Lt));
        assert_eq!(panel.flow.scroll, 0.);
    }

    #[test]
    fn confirmation_button_focus_is_separate_from_scroll_and_resets_on_change() {
        let mut page = Page::new("test", "").style(Style::Confirm).fields([
            Field::new("what", "").readonly(),
            Field::new("do", "确认").confirm(Emphasis::Danger),
        ]);
        let mut p = Panel::new(page.clone());
        assert_eq!(p.buttons().len(), 2);
        assert!(p.step(Nav::Down));
        assert_eq!(p.focused_button(), Some(Nav::B));
        assert!(p.step(Nav::Right));
        assert_eq!(p.focused_button(), Some(Nav::Y));
        assert!(p.field().is_none());
        assert!(p.step(Nav::Up));
        assert_eq!(p.field().unwrap().key, "what");
        p.step(Nav::Down);
        p.step(Nav::Right);
        page.fields[0].label = "different path".into();
        p.replace(page);
        assert_eq!(p.focused_button(), None);
        assert_eq!(p.footer_command(Nav::Y, Instant::now(), false), None);
        let only = Panel::new(
            Page::new("test", "")
                .style(Style::Confirm)
                .fields([Field::new("do", "").confirm(Emphasis::Primary)]),
        );
        assert_eq!(only.focused_button(), Some(Nav::B));
    }

    #[test]
    fn a_replaced_patch_plan_or_focus_change_rearms_the_install_guard() {
        let mut page = Page::new("patch.preview", "安装预览").fields([side(
            "patch.install",
            Nav::Y,
            Emphasis::Danger,
        )]);
        page.revision = 1;
        let mut panel = Panel::new(page.clone());
        let expired = Instant::now() - DOUBLE_PRESS;
        panel.guard_until = Some(expired);
        panel.replace(page.clone());
        assert_eq!(panel.guard_until, Some(expired));
        page.revision = 2;
        panel.replace(page);
        let early = panel.guard_until.unwrap() - Duration::from_millis(1);
        assert!(early > expired);
        assert!(panel.footer_command(Nav::Y, early, false).is_none());
        assert_eq!(
            panel.footer_command(Nav::Y, early, true),
            Some((2, "patch.install".into()))
        );
        panel.guard_until = Some(expired);
        panel.rearm_install();
        assert!(panel.guard_until.unwrap() > expired);
    }

    #[test]
    fn newly_presented_warning_and_danger_actions_block_double_press() {
        for tone in [Emphasis::Danger, Emphasis::Warning] {
            let mut page = Page::new("confirm", "").style(Style::Confirm).fields([
                Field::new("path", "来源").readonly(),
                side("yes", Nav::Y, tone),
                side("prev", Nav::X, Emphasis::Normal),
            ]);
            page.cursor = "yes".into();
            let mut p = Panel::new(page.clone());
            let deadline = p.guard_until.unwrap();
            assert!(p.field().unwrap().disabled);
            let shown = deadline - DOUBLE_PRESS;
            let mut last = None;
            assert!(fresh_y(&mut last, shown));
            assert_eq!(
                p.footer_command(Nav::Y, shown, true),
                Some((0, "yes".into()))
            );
            let fast = shown + Duration::from_millis(80);
            assert_eq!(
                p.footer_command(Nav::Y, fast, fresh_y(&mut last, fast)),
                None
            );
            let early = deadline - Duration::from_millis(1);
            assert_eq!(p.footer_command(Nav::Y, early, false), None);
            assert_eq!(
                p.footer_command(Nav::X, early, false),
                Some((0, "prev".into()))
            );
            page.revision = 15;
            p.replace(page);
            assert_eq!(
                p.footer_command(Nav::Y, deadline, false),
                Some((15, "yes".into()))
            );
        }
    }

    #[test]
    fn live_refresh_only_preserves_opted_in_unchanged_non_secret_edits() {
        let plain = Field::new("duration", "时间").edit(4).value("60");
        let stable = plain.clone().keep_edit();
        let choice = Field::new("timeout", "熄灯")
            .choice(["30", "60"], 1)
            .keep_edit();
        for f in [stable.clone(), choice] {
            let mut next = Page::new("display", "显示").fields([f.clone()]);
            let p = Panel::new(next.clone());
            next.revision = 4;
            next.push(Field::new("brightness", "亮度").value("0"));
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), Some(4));
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 3), None);
            next.fields[0].detail = "已更新".into();
            next.progress = "主页只读状态更新".into();
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), Some(4));
            next.fields[0].disabled = true;
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), None);
            next.fields[0].disabled = false;
            next.fields[0].value.push('1');
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), None);
            next.fields[0] = f.clone();
            next.id = "other".into();
            assert_eq!(p.renewed_edit(Some(&next), &f.key, 0), None);
            assert_eq!(p.renewed_edit(None, &f.key, 0), None);
        }
        for f in [
            plain,
            stable.clone().password(),
            stable.clone().off(true),
            stable.action(),
        ] {
            let mut next = Page::new("p", "").fields([f]);
            let p = Panel::new(next.clone());
            next.revision = 1;
            assert_eq!(p.renewed_edit(Some(&next), "duration", 0), None);
        }
    }

    #[test]
    fn stable_cursor_reorder_and_uneven_last_row() {
        let mut p = Panel::new(
            Page::new("t", "")
                .style(Style::Tiles)
                .fields((0..7).map(|i| Field::new(i.to_string(), ""))),
        );
        for key in [Nav::Right, Nav::Down, Nav::Down, Nav::Down] {
            p.step(key);
        }
        assert_eq!(p.index, 6);
        p.flow.reveal(p.index, &mut p.offset, 396.);
        assert_eq!(p.offset, 2);
        let mut next = p.page.clone();
        next.fields.reverse();
        p.replace(next);
        assert_eq!(p.index, 0);
        p.flow.reveal(p.index, &mut p.offset, 396.);
        assert_eq!(p.offset, 0);
    }

    #[test]
    fn grouped_settings_restore_their_row_and_scroll_on_both_pane_sizes() {
        use wdeck_protocol::{SettingsCategory, SettingsPage};
        let active = SettingsCategory::Input;
        let mut page = Page::new(active.page_id(), "系统设置");
        page.settings = Some(SettingsPage {
            active,
            categories: vec![(active, Vec::new())],
        });
        for i in 0..24 {
            let field = Field::new(format!("key.{i}"), "选项").toggle(true);
            page.push(match i {
                0 => field.section("手柄"),
                4 => field.section("键盘"),
                _ => field,
            });
        }
        for (width, height) in [(410., 360.), (1280. * 0.68, 540.)] {
            let mut panel = Panel::new(page.clone());
            panel.viewport = Some((width, false, true));
            panel.replace(page.clone());
            assert_eq!(panel.flow.rows[4].y - panel.flow.rows[4].top, 26.);
            assert_eq!(panel.flow.rows[5].y, panel.flow.rows[5].top);
            for _ in 0..3 {
                assert!(panel.step(Nav::Rt));
            }
            let (window, _) = panel.flow.reveal(panel.index, &mut panel.offset, height);
            assert!(window.contains(&18) && panel.flow.scroll > 0.);
            let saved = crate::Bookmark::capture(&panel).unwrap();
            let scroll = panel.flow.scroll;
            panel.replace(Page::new(SettingsCategory::Audio.page_id(), "系统设置"));
            panel.replace(page.clone());
            assert!(panel.locate(&saved.restore(&panel.page).unwrap()));
            panel.restore_anchor(saved.offset.unwrap());
            panel.flow.reveal(panel.index, &mut panel.offset, height);
            assert_eq!(panel.index, 18);
            assert_eq!(panel.flow.scroll, scroll);
            assert!(panel.pan(-180., true));
            assert!(panel.index < 18);
        }
    }

    #[test]
    fn a_management_entry_restores_a_stable_choice_only_in_its_own_task() {
        use wdeck_protocol::{ManagementNavigation, SettingsMove};
        let choice = |options, index| {
            Field::new("mode", "模式")
                .keep_edit()
                .choice_with_values(options, index)
        };
        let field = choice([("one", "同名"), ("two", "同名")], 0);
        let mut page = Page::new("edit", "").fields([field.clone()]);
        page.revision = 7;
        page.management_navigation = Some(ManagementNavigation {
            task: "app:a".into(),
            entry: 3,
            movement: SettingsMove::Open,
        });
        let mut parent = Panel::new(page.clone());
        let mut menu = Panel::dropdown(&field, 7, &mut None).unwrap();
        menu.step(Nav::Down);
        page.revision = 8;
        page.fields[0] = choice([("two", "二"), ("one", "一")], 1);
        menu.refresh_choice(&parent, &page).unwrap();
        assert_eq!(menu.field().unwrap().key, "two");
        assert_eq!(menu.choice.as_ref().unwrap().revision, 8);
        parent.replace(page.clone());
        page.management_navigation.as_mut().unwrap().entry = 4;
        assert!(menu.refresh_choice(&parent, &page).is_none());
        page.management_navigation.as_mut().unwrap().entry = 3;
        page.management_navigation.as_mut().unwrap().task = "app:b".into();
        assert!(menu.refresh_choice(&parent, &page).is_none());
    }

    #[test]
    fn snapshots_exclude_private_fields_even_in_footers_and_previews() {
        use wdeck_protocol::{SettingsCategory, SettingsPage};
        let secret = Field::new("pin", "").password();
        let plain = Page::new("edit", "").fields([Field::new("name", "").edit(32)]);
        assert!(Panel::new(plain.clone()).can_park());
        assert!(!Panel::new(plain.clone().style(Style::Confirm)).can_park());
        let mut page = plain.clone();
        page.fields.push(secret.clone());
        let mut panel = Panel::new(page);
        assert!(!panel.can_park());
        panel.replace(plain.clone());
        assert!(panel.can_park());
        let mut page = plain.clone();
        // Simulate a malformed wire field without violating the action
        // builder's precondition. Footer placement cannot grant persistence.
        let mut malformed = secret.clone();
        malformed.footer = Field::new("action", "")
            .action()
            .footer(Nav::Y, Emphasis::Primary)
            .footer;
        page.fields.push(malformed);
        assert!(!Panel::new(page).can_park());
        let mut page = plain;
        let active = SettingsCategory::Display;
        page.settings = Some(SettingsPage {
            active,
            categories: vec![(active, vec![secret])],
        });
        assert!(!Panel::new(page).can_park());
    }

    #[test]
    fn a_menu_cannot_reuse_an_ambiguous_snapshot_or_a_disabled_field() {
        for items in [["same", "same"], ["one", "two"]] {
            let field = Field::new("mode", "").keep_edit().choice(items, 0);
            let mut next = Page::new("modes", "").fields([field.clone()]);
            let panel = Panel::new(next.clone());
            let mut menu = Panel::dropdown(&field, 0, &mut None).unwrap();
            menu.step(Nav::Down);
            next.revision = 1;
            if items[0] == "one" {
                next.fields[0] = field.clone().choice(["two", "one"], 1);
            }
            assert!(menu.refresh_choice(&panel, &next).is_none());
            next.fields[0] = field.clone().off(true);
            assert!(menu.refresh_choice(&panel, &next).is_none());
            next.fields = vec![field.clone(), field];
            assert!(menu.refresh_choice(&panel, &next).is_none());
            assert!(Panel::new(next).page.fields.iter().all(|f| f.disabled));
        }
    }

    #[test]
    fn replay_does_not_reapply_the_initial_cursor_or_use_a_new_neighbor() {
        let mut page = Page::new("display", "")
            .fields(["wifi", "profile", "audio", "other"].map(|k| Field::new(k, k)));
        page.cursor = "wifi".into();
        let mut panel = Panel::new(page.clone());
        panel.step(Nav::Down);
        panel.replace(page.clone());
        assert_eq!(panel.field().unwrap().key, "profile");
        let mut refresh = page.clone();
        refresh.cursor.clear();
        panel.replace(refresh);
        page.revision += 1;
        page.fields.swap(1, 3);
        page.fields.pop();
        panel.replace(page.clone());
        assert_eq!(panel.field().unwrap().key, "audio");
        page.cursor_request = 3;
        panel.replace(page.clone());
        assert_eq!(panel.field().unwrap().key, "wifi");
        panel.step(Nav::Down);
        panel.replace(page);
        assert_eq!(panel.field().unwrap().key, "other");
    }

    #[test]
    fn control_center_refresh_follows_the_card_or_slider_key() {
        let mut page = Page::new("rail.controls", "")
            .style(Style::ControlCenter)
            .fields([
                Field::new("quiet", "").toggle(false).span(1),
                Field::new("quick.light", "").toggle(false).span(1),
                Field::new("reduced", "").toggle(false).span(1),
                Field::new("brightness", "").range(1, 100, 1, 40).span(2),
                Field::new("volume", "").range(0, 100, 5, 60).span(2),
            ]);
        let mut panel = Panel::new(page.clone());
        assert!(panel.locate("reduced"));
        page.fields.swap(0, 2);
        page.revision += 1;
        panel.replace(page.clone());
        assert_eq!(panel.field().unwrap().key, "reduced");
        assert_eq!(panel.index, 0);

        assert!(panel.locate("volume"));
        page.fields.drain(..3);
        page.revision += 1;
        panel.replace(page);
        assert_eq!(panel.field().unwrap().key, "volume");
        assert!(panel.step(Nav::Up));
        assert_eq!(panel.field().unwrap().key, "brightness");
    }
}
