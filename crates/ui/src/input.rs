use super::{Action, Context, Edit, Panel};
use crate::keyboard::{editor, Modifiers, PopupAction};
use crate::SidebarFocus;
use wdeck_protocol::*;

pub(super) const EDIT_CONFLICT: &str = "原值已更新，草稿未提交。请返回后重新核对";

// A validated footer tap can toggle a card, but only a fresh physical
// shortcut can bypass a newly shown confirmation's double-press guard.
pub(super) enum YPress {
    FreshShortcut,
    Footer,
}

// System values may originate from a finer-grained control. Always send a
// legal neighboring tick, even when the maximum isn't a multiple of step.
pub(super) fn range_value(
    min: i32,
    max: i32,
    step: i32,
    value: i32,
    amount: Option<f32>,
    delta: i32,
) -> Option<i32> {
    if step <= 0 || min >= max || amount.is_some_and(|q| !q.is_finite()) {
        return None;
    }
    let base = i64::from(min);
    let span = i64::from(max) - base;
    let step = i64::from(step);
    let current = i64::from(value.clamp(min, max)) - base;
    let position = match amount {
        Some(q) => {
            let x = span as f64 * f64::from(q.clamp(0., 1.));
            let lo = x as i64 / step * step;
            let hi = (lo + step).min(span);
            if x * 2. < (lo + hi) as f64 {
                lo
            } else {
                hi
            }
        }
        // A powered-off backlight reads zero, below its first writable tick.
        None if value < min => 0,
        None if delta < 0 => (current - 1).max(0) / step * step,
        None => (current / step + 1) * step,
    };
    Some((base + position.min(span)) as i32)
}

fn preview_value(page: &Page, field: &Field) -> Option<Page> {
    if (page.game_preview.is_none() && page.sources == 0)
        || !matches!(field.control, Control::Read | Control::Path)
    {
        return None;
    }
    let mut label = &field.label;
    let mut text = String::new();
    if field.control == Control::Path {
        // Page::path splits one path into consecutive two-line cells. Selecting
        // any continuation must reveal the full value in the original order.
        let (prefix, _) = field.key.rsplit_once('-')?;
        for part in &page.fields {
            if part.control == Control::Path
                && part
                    .key
                    .rsplit_once('-')
                    .is_some_and(|(key, _)| key == prefix)
            {
                if text.is_empty() {
                    label = &part.label;
                }
                text.push_str(&part.detail);
                text.push_str(&part.value);
            }
        }
    } else {
        text.push_str(&field.value);
        if !field.detail.is_empty() {
            if !text.is_empty() {
                text.push_str(" · ");
            }
            text.push_str(&field.detail);
        }
    }
    if text.is_empty() {
        return None;
    }
    let mut reader = Page::new("preview.value", label).style(Style::Dialog);
    reader.path("value", "内容", std::path::Path::new(&text));
    Some(reader)
}

/// The detail header can still be collapsed while its device is busy.
#[derive(Default)]
pub struct ControlActions {
    pub details: bool,
    pub toggle: bool,
    pub action: bool,
    pub adjust: bool,
}

impl ControlActions {
    pub fn new(field: &Field, expanded: bool) -> Self {
        Self {
            details: !field.details.is_empty() && (expanded || !field.disabled),
            toggle: !field.disabled && matches!(field.control, Control::Toggle(_)),
            action: !expanded
                && !field.disabled
                && field.details.is_empty()
                && matches!(field.control, Control::Action),
            adjust: Adjustment::scale(field).is_some(),
        }
    }
}

pub(crate) struct Adjustment {
    page: String,
    field: String,
    generation: u64,
    scale: (i32, i32, i32),
}
impl Adjustment {
    pub(super) fn scale(field: &Field) -> Option<(i32, i32, i32)> {
        match field.control {
            Control::Range { min, max, step, .. } if !field.disabled && min < max && step > 0 => {
                Some((min, max, step))
            }
            _ => None,
        }
    }
    fn start(page: &Page, field: &Field) -> Option<Self> {
        Some(Self {
            page: page.id.clone(),
            field: field.key.clone(),
            generation: field.control_generation,
            scale: Self::scale(field)?,
        })
    }
    fn matches(&self, page: &Page, field: &Field) -> bool {
        self.page == page.id
            && self.field == field.key
            && self.generation == field.control_generation
            && Self::scale(field) == Some(self.scale)
    }
}
impl Context {
    pub fn end_adjustment(&mut self) {
        self.adjusting = None;
    }

    fn submit(
        &mut self,
        revision: u64,
        key: String,
        value: String,
        remote: bool,
    ) -> Option<Action> {
        if remote {
            self.send(Command::Field {
                revision,
                key,
                value,
            });
            None
        } else {
            Some(Action::Change(key, value))
        }
    }
    fn submit_editor(&mut self) -> Option<Action> {
        if self.commit_word() {
            return None;
        }
        if matches!(
            self.edit,
            Some(Edit::Field {
                conflicted: true,
                ..
            })
        ) {
            self.message(EDIT_CONFLICT);
            return None;
        }
        if self.remote_suspended() && matches!(self.edit, Some(Edit::Field { remote: true, .. })) {
            self.message("正在更新设置，请稍后确认");
            return None;
        }
        let value = self.w.get_value().to_string();
        if value.chars().count() > self.editor_limit || value.chars().any(char::is_control) {
            self.message("输入太长或含有不可用的字符");
            return None;
        }
        let edit = self.edit.take();
        self.end_edit();
        match edit {
            Some(Edit::Field {
                revision,
                key,
                remote,
                ..
            }) => self.submit(revision, key, value, remote),
            Some(Edit::Custom(key)) => Some(Action::Change(key, value)),
            None => None,
        }
    }

    fn apply_editor_key(&mut self, code: &str, modifiers: Modifiers) -> Option<Action> {
        match code {
            "enter" | "menu" => return self.submit_editor(),
            "f10" if modifiers.shift => return self.submit_editor(),
            "escape" if self.cancel_word() => {}
            "escape" if self.editor_manual => {}
            "escape" => {
                if self.w.get_editor_keys() {
                    self.editor_keyboard(false);
                } else {
                    self.end_edit();
                }
            }
            _ if self.compose_key(code, modifiers) => {}
            _ => editor::type_key(&self.w, code, modifiers),
        }
        None
    }

    fn popup_action(&mut self, action: Option<PopupAction>) -> Option<Action> {
        match action {
            Some(PopupAction::Type(chord)) => {
                self.keyboard.render(&self.w);
                return self.apply_editor_key(chord.key, chord.modifiers);
            }
            Some(PopupAction::Move) => {
                self.keyboard.cancel_touch();
                self.w.set_keyboard_top(!self.w.get_keyboard_top());
                if self.status.observe_overlay_bounds {
                    self.publish_editor();
                }
            }
            Some(PopupAction::Hide) if self.cancel_word() => {}
            Some(PopupAction::Hide) => self.editor_keyboard(false),
            Some(PopupAction::Submit) => return self.submit_editor(),
            None => {}
        }
        self.keyboard.render(&self.w);
        None
    }

    fn toggle_password(&mut self) {
        if self.active && self.edit.is_some() && self.w.get_secret() {
            self.w.set_reveal_password(!self.w.get_reveal_password());
        }
    }

    fn edit_pad(&mut self, nav: Nav, pressed: bool) -> Option<Action> {
        if self.keyboard.select_a(nav, pressed) {
            if self.w.get_secret() {
                self.toggle_password();
            } else {
                self.cycle_language();
            }
            return None;
        }
        if pressed && !self.w.get_editor_keys() {
            match nav {
                Nav::B if self.cancel_word() => return None,
                Nav::B => {
                    self.end_edit();
                    return None;
                }
                Nav::A | Nav::Up | Nav::Down | Nav::Left | Nav::Right => {
                    self.editor_keyboard(true);
                    return None;
                }
                _ => {}
            }
        }
        let action = self.keyboard.pad(nav, pressed);
        self.popup_action(action)
    }

    fn field(&mut self, amount: Option<f32>, delta: i32) -> Option<Action> {
        let remote = self.local.is_none();
        if self.remote_suspended()
            && (remote
                || self
                    .local
                    .as_ref()
                    .and_then(|menu| menu.choice.as_ref())
                    .is_some_and(|c| c.local_parent.is_none()))
        {
            return None;
        }
        if self
            .notice_feed()
            .and_then(Panel::field)
            .is_some_and(|f| crate::notice::action(&f.key))
            && !self.notice_action_visible()
        {
            return None;
        }
        let input_epoch = self.input_epoch;
        let p = self.panel_mut()?;
        let revision = p.page.revision;
        let field = p.field()?.clone();
        if remote {
            if let Some(page) = preview_value(&p.page, &field) {
                self.show(page);
                return None;
            }
        }
        if field.disabled {
            return None;
        }
        if let Some(choice) = p.choice.take() {
            let value = field.key;
            self.local = None;
            let parent = choice.local_parent.as_deref().or(self.remote.as_ref())?;
            if !parent.page.accepts(choice.revision, &choice.field, &value) {
                return None;
            }
            return self.submit(
                choice.revision,
                choice.field,
                value,
                choice.local_parent.is_none(),
            );
        }
        let key = field.key.clone();
        let value = match field.control {
            Control::Read | Control::Path | Control::Progress { .. } => return None,
            Control::Text { .. } => {
                if remote && p.text_candidates(&field) {
                    return self.submit(revision, field.details, String::new(), remote);
                }
                self.edit_text(&field, revision, remote);
                return None;
            }
            Control::Toggle(v) => (!v).to_string(),
            Control::Range {
                min,
                max,
                step,
                value,
            } => {
                let token = p.range_token(&field, input_epoch)?;
                let shown = p.range_intent(&token).unwrap_or(value);
                let next = range_value(min, max, step, shown, amount, delta)?;
                let action = self.write_range(&field, next);
                if action.is_some() && !remote {
                    self.local = None;
                }
                return action;
            }
            Control::Choice { .. } => {
                if let Some(menu) = Panel::dropdown(&field, revision, &mut self.local) {
                    self.local = Some(menu);
                }
                return None;
            }
            _ => String::new(),
        };
        if !remote && self.local.is_some() {
            self.local = None;
            return Some(Action::Change(key, value));
        }
        self.submit(revision, key, value, remote)
    }

    fn edit_text(&mut self, field: &Field, revision: u64, remote: bool) {
        if let Control::Text { secret, limit } = field.control {
            self.editor(
                &field.label,
                &field.value,
                limit,
                secret,
                Edit::Field {
                    key: field.key.clone(),
                    remote,
                    revision,
                    conflicted: false,
                },
            );
        }
    }

    fn write_range(&mut self, field: &Field, next: i32) -> Option<Action> {
        if field.range_edit.is_some() {
            return None;
        }
        let Control::Range { value, .. } = field.control else {
            return None;
        };
        let remote = self.local.is_none();
        let sequence = self.link.serial.saturating_add(1);
        let epoch = self.input_epoch;
        let panel = self.panel_mut()?;
        let revision = panel.page.revision;
        let token = panel.range_token(field, epoch)?;
        if next == panel.range_intent(&token).unwrap_or(value) {
            return None;
        }
        let generation = field.control_generation;
        let tracked = remote && generation != 0;
        panel.set_range_intent(token, next, tracked.then_some(sequence));
        let value = next.to_string();
        let key = field.key.clone();
        if tracked {
            self.send(Command::Adjust {
                revision,
                control_generation: generation,
                key,
                value,
            });
            None
        } else {
            self.submit(revision, key, value, remote)
        }
    }

    fn reset_field(&self) -> Option<(&Field, &str, bool)> {
        if self.edit.is_some()
            || self.remote_suspended()
            || (self.shell_panel() && self.w.get_on_rail())
            || self.settings_categories_focused()
            || self.settings_waiting()
        {
            return None;
        }
        let panel = self.panel()?;
        let field = panel.field()?;
        if panel.candidate_text(field) {
            return None;
        }
        // The focus cursor is by index. Submission uses a unique field key.
        panel.page.field(&field.key)?;
        let (value, unchanged) = field.reset_value()?;
        let unchanged = match field.control {
            Control::Range { .. } => panel
                .range_token(field, self.input_epoch)
                .and_then(|token| panel.range_intent(&token))
                .map_or(unchanged, |next| value.parse::<i32>() == Ok(next)),
            _ => unchanged,
        };
        Some((field, value, unchanged))
    }

    pub(crate) fn reset_hint(&self) -> Option<crate::Hint> {
        let (field, _, unchanged) = self.reset_field()?;
        let label = if field.default_label.is_empty() {
            "恢复默认"
        } else {
            &field.default_label
        };
        let mut hint = crate::hint(Nav::X, label, Emphasis::Normal, unchanged);
        hint.action = self.focus_action("Reset", &field.key)?.into();
        Some(hint)
    }

    pub(crate) fn focus_action(&self, action: &str, key: &str) -> Option<String> {
        let panel = self.panel()?;
        Some(format!(
            "{action}:{}:{}:{}:{}:{key}",
            self.input_epoch,
            panel.page.revision,
            panel.page.id.len(),
            panel.page.id
        ))
    }

    fn reset_focused(&mut self) -> Option<Action> {
        let (field, value, unchanged) = self.reset_field()?;
        if unchanged {
            return None;
        }
        if matches!(field.control, Control::Range { .. }) {
            return self.write_range(&field.clone(), value.parse().ok()?);
        }
        let (key, value) = (field.key.clone(), value.to_owned());
        self.submit(
            self.panel()?.page.revision,
            key,
            value,
            self.local.is_none(),
        )
    }

    fn edit_candidate_text(&mut self, key: Option<&str>) -> Option<Action> {
        if self.remote_suspended() || self.local.is_some() {
            return None;
        }
        let panel = self.remote.as_mut()?;
        let field = if let Some(key) = key {
            panel.page.field(key)
        } else {
            panel.field()
        }
        .filter(|field| panel.candidate_text(field))?
        .clone();
        let revision = panel.page.revision;
        panel.locate(&field.key);
        self.edit_text(&field, revision, true);
        None
    }

    fn page_shortcut(&mut self, nav: Nav, fresh_y: bool) -> Option<Action> {
        let (revision, key) =
            self.panel()?
                .footer_command(nav, std::time::Instant::now(), fresh_y)?;
        if self.notice_feed().is_some() {
            match key.as_str() {
                "notices.clear" => {
                    self.clear_presented_notices();
                    return None;
                }
                "notices.dismiss" => {
                    self.dismiss_presented_notice();
                    return None;
                }
                "notices.latest" => self.w.set_sidebar_focus(SidebarFocus::Content),
                _ => {}
            }
        }
        let remote = self.local.take().is_none();
        self.submit(revision, key, String::new(), remote)
    }
    fn download_action(&mut self, target: Option<&str>, value: &str) -> Option<Action> {
        let panel = self.remote.as_mut()?;
        if let Some(key) = target {
            if !panel.locate(key) {
                return None;
            }
        }
        let field = panel.field()?;
        let revision = panel.page.revision;
        if !matches!(field.control, Control::Download { .. })
            || !panel.page.accepts(revision, &field.key, value)
        {
            return None;
        }
        let key = field.key.clone();
        self.submit(revision, key, value.to_owned(), true)
    }
    fn pointer_field(&mut self, id: &str, amount: Option<f32>, shell: bool) -> Option<Action> {
        self.adjusting = None;
        if !self.panel_mut()?.locate(id) {
            return None;
        }
        self.focus_settings_content();
        if shell {
            self.w.set_sidebar_focus(SidebarFocus::Content);
            self.notice_selection();
        }
        if amount.is_none()
            && self
                .panel()?
                .field()
                .is_some_and(|field| matches!(field.control, Control::Range { .. }))
        {
            return None;
        }
        self.field(amount, 0)
    }

    fn pointer_range(&mut self, token: &str, amount: f32, shell: bool) -> Option<Action> {
        if !self.active {
            return None;
        }
        let panel = self.panel()?;
        let mut fields =
            panel.page.fields.iter().filter(|field| {
                panel.range_token(field, self.input_epoch).as_deref() == Some(token)
            });
        let field = fields.next()?;
        if fields.next().is_some() {
            return None;
        }
        let key = field.key.clone();
        self.pointer_field(&key, Some(amount), shell)
    }

    fn shell_panel(&self) -> bool {
        self.sidebar()
            && !self.w.get_wide_editor()
            && self.local.is_none()
            && self
                .remote
                .as_ref()
                .is_some_and(|panel| !panel.page.dialog())
    }

    pub fn adjustable_control(&self) -> Option<&Field> {
        if self.local.is_some()
            || self.remote_suspended()
            || self.settings_waiting()
            || self.settings_categories_focused()
            || self.shell_panel() && self.w.get_on_rail()
        {
            return None;
        }
        let panel = self.remote.as_ref()?;
        panel
            .field()
            .filter(|field| !panel.page.dialog() && Adjustment::scale(field).is_some())
    }

    pub fn adjusted_control(&self) -> Option<&Field> {
        let current = self.adjusting.as_ref()?;
        let field = self.adjustable_control()?;
        current
            .matches(&self.remote.as_ref()?.page, field)
            .then_some(field)
    }

    pub(crate) fn pan_sheet(&mut self, dy: f32, dragging: bool) -> bool {
        if self.settings_waiting() || self.panel().is_some_and(Panel::tune_busy) {
            return false;
        }
        self.adjusting = None;
        self.panel_mut()
            .is_some_and(|panel| panel.pan(dy, dragging))
    }

    pub(crate) fn filter(&mut self, mut event: Action, y_press: Option<YPress>) -> Option<Action> {
        if self.tune_input(&event) {
            return None;
        }
        if matches!(event, Action::Dismiss | Action::Context(_)) {
            self.adjusting = None;
        }
        if self.active && self.edit.is_some() {
            match &event {
                Action::Receive(Event::ToggleKeyboard) => {
                    self.editor_keyboard(true);
                    return None;
                }
                Action::Receive(Event::KeyboardPad {
                    token,
                    nav,
                    pressed,
                }) => {
                    return if *token == self.editor_token && self.w.get_editor_keys() {
                        self.edit_pad(*nav, *pressed)
                    } else {
                        None
                    };
                }
                Action::Receive(Event::KeyboardReset { token }) => {
                    if *token == self.editor_token {
                        self.words.clear(&self.w);
                        self.w.set_reveal_password(false);
                        self.keyboard.reset();
                        self.editor_keyboard(false);
                    }
                    return None;
                }
                Action::Receive(Event::EditorContact { token, sequence }) => {
                    if *token == self.editor_token {
                        self.words.lower_press(*sequence);
                    }
                    return None;
                }
                Action::Receive(Event::EditorKey {
                    token,
                    sequence,
                    code,
                    ctrl,
                    alt,
                    shift,
                }) => {
                    if *token == self.editor_token && self.words.lower_release(*sequence) {
                        return self.apply_editor_key(
                            code,
                            Modifiers {
                                ctrl: *ctrl,
                                alt: *alt,
                                shift: *shift,
                            },
                        );
                    }
                    return None;
                }
                _ => {}
            }
        }
        if matches!(
            event,
            Action::Receive(_) | Action::Render | Action::Resize | Action::Dismiss
        ) {
            return Some(event);
        }
        if let Action::Custom(text) = &event {
            let text = if let Some(tagged) = text.strip_prefix("Editor/") {
                let (version, action) = tagged.split_once('/')?;
                if !self.active
                    || self.edit.is_none()
                    || !self.words.matches(self.editor_token, version)
                {
                    return None;
                }
                action
            } else {
                text.as_str()
            };
            if let Some(action) = text.strip_prefix("Word/") {
                self.word_button(action);
                return None;
            }
            event = match text {
                "Accept" if self.edit.is_some() => return self.submit_editor(),
                "EditorOutside" if self.editor_manual => return None,
                "EditorEscape" if self.editor_manual => {
                    self.cancel_word();
                    return None;
                }
                "EditorOutside" | "EditorEscape" => Action::Nav(Nav::B),
                "EditorReveal" => {
                    self.toggle_password();
                    return None;
                }
                "EditorCancel" if self.edit.is_some() => {
                    self.end_edit();
                    return None;
                }
                "EditorKeyboard" if self.edit.is_some() => {
                    self.editor_keyboard(true);
                    return None;
                }
                "EditorPaste" if self.edit.is_some() && !self.w.get_secret() => {
                    self.cancel_word();
                    editor::type_key(
                        &self.w,
                        "v",
                        Modifiers {
                            ctrl: true,
                            ..Modifiers::default()
                        },
                    );
                    return None;
                }
                "Exit" => {
                    self.adjusting = None;
                    return Some(event);
                }
                "Dismiss" => {
                    self.adjusting = None;
                    self.end_edit();
                    self.local = None;
                    self.send(if self.sidebar() {
                        Command::Quick
                    } else {
                        Command::Back
                    });
                    return None;
                }
                s if s.starts_with("Reset:") => {
                    if self
                        .reset_hint()
                        .is_some_and(|hint| hint.action.as_str() == s)
                    {
                        return self.reset_focused();
                    }
                    return None;
                }
                s if s.starts_with("PageX:") => {
                    if self.edit.is_some()
                        || self.settings_waiting()
                        || self.settings_categories_focused()
                    {
                        return None;
                    }
                    let (field, _) = self.panel()?.footer(Nav::X)?;
                    if self.focus_action("PageX", &field.key).as_deref() == Some(s) {
                        return self.page_shortcut(Nav::X, false);
                    }
                    return None;
                }
                s => {
                    if let Some(nav) = navigation(s) {
                        Action::Nav(nav)
                    } else {
                        event
                    }
                }
            };
        }
        if self.edit.is_some() {
            return match event {
                Action::Nav(nav) => {
                    let result = self.edit_pad(nav, true);
                    if self.edit.is_some() {
                        self.edit_pad(nav, false);
                    }
                    result
                }
                Action::Touch(kind, x, y) if self.w.get_editor_keys() => {
                    let action = self.keyboard.touch(&kind, x, y);
                    self.popup_action(action)
                }
                _ => None,
            };
        }
        if let Action::Nav(Nav::Home) = event {
            self.cancel_order();
            self.adjusting = None;
            self.send(Command::Home);
            return None;
        }
        if self.gallery_page() && self.local.is_none() {
            return (!self.remote_suspended()).then_some(event);
        }
        if self.panel().is_none() || self.picker.is_some() && self.local.is_none() {
            return Some(event);
        }
        if matches!(event, Action::Nav(Nav::Lt)) && self.inspect_transfer() {
            return None;
        }
        if self.layout_input(&event) || self.map_input(&event) {
            return None;
        }
        let suspended = self.remote_suspended();
        if let Some(p) = self.remote.as_mut().filter(|_| self.local.is_none()) {
            if let Some(order) = &mut p.order {
                if suspended {
                    return None;
                }
                match order.event(&event, &mut p.index, &p.page) {
                    crate::order::Response::Pass => {}
                    crate::order::Response::Handled => return None,
                    crate::order::Response::Send(key, value) => {
                        let revision = p.page.revision;
                        return self.submit(revision, key, value, true);
                    }
                }
            }
        }
        if self.local.is_none() && self.panel()?.page.is_download_list() {
            if suspended {
                return None;
            }
            match &event {
                Action::Nav(Nav::X) => return self.download_action(None, "quick"),
                Action::Nav(Nav::Y) => return self.download_action(None, "menu"),
                Action::Context(key) => return self.download_action(Some(key), "menu"),
                Action::Custom(action) => {
                    if let Some(key) = action.strip_prefix("DownloadQuick:") {
                        return self.download_action(Some(key), "quick");
                    }
                }
                _ => {}
            }
        }
        if let Action::Nav(n @ (Nav::Lb | Nav::Rb)) = event {
            if self.panel()?.footer(n).is_some() {
                return self.page_shortcut(n, false);
            }
        }
        let floating = self.w.get_floating_reader();
        if floating && matches!(event, Action::Tab(_) | Action::Nav(Nav::Lb | Nav::Rb)) {
            return None;
        }
        let shell = self.shell_panel() && !floating;
        let rail = shell && self.w.get_on_rail();
        // Latest and clear apply to the whole tab. Dismiss requires a
        // selected notification and never falls through to another action.
        if shell && self.panel()?.page.style == Style::Feed {
            if let Action::Nav(nav @ (Nav::X | Nav::Y | Nav::Lt)) = event {
                if self.panel()?.footer(nav).is_some() {
                    return self.page_shortcut(nav, false);
                }
            }
        }
        if shell
            && (matches!(
                event,
                Action::Tab(_) | Action::Nav(Nav::Lb | Nav::Rb | Nav::Power)
            ) || (rail && matches!(event, Action::Nav(_))))
        {
            self.adjusting = None;
            return Some(event);
        }
        if self.settings_input(&event) {
            return None;
        }
        if shell
            && matches!(
                self.remote.as_ref()?.page.style,
                Style::ControlCenter | Style::ControlDetail
            )
        {
            let panel = self.remote.as_ref()?;
            let expanded = panel.page.style == Style::ControlDetail;
            let card = match &event {
                Action::Custom(action) => action
                    .strip_prefix("Details:")
                    .and_then(|key| panel.page.field(key)),
                Action::Nav(Nav::A | Nav::Y)
                    if !rail && self.adjusting.is_none() && (!expanded || panel.index == 0) =>
                {
                    panel.field()
                }
                _ => None,
            };
            if let Some(card) = card {
                let actions = ControlActions::new(card, expanded);
                if matches!(event, Action::Nav(Nav::Y)) {
                    if y_press.is_some() && actions.details && actions.toggle {
                        return self.field(None, 0);
                    }
                    return None;
                }
                if actions.details {
                    let revision = panel.page.revision;
                    let key = card.key.clone();
                    self.remote.as_mut()?.locate(&key);
                    self.adjusting = None;
                    self.w.set_sidebar_focus(SidebarFocus::Content);
                    self.send(if expanded {
                        Command::Back
                    } else {
                        Command::Details { revision, key }
                    });
                    return None;
                }
                // Single-action cards and sliders use the ordinary A path.
                if !actions.adjust && !actions.toggle && !actions.action {
                    return None;
                }
            }
        }
        // Context requests can edit metadata text or open a declared menu.
        match &event {
            Action::Nav(Nav::X)
                if self
                    .panel()
                    .is_some_and(|p| p.field().is_some_and(|f| p.candidate_text(f))) =>
            {
                return self.edit_candidate_text(None)
            }
            Action::Context(id)
                if self
                    .panel()?
                    .page
                    .field(id)
                    .is_some_and(|f| self.panel().is_some_and(|p| p.candidate_text(f))) =>
            {
                return self.edit_candidate_text(Some(id));
            }
            Action::Nav(Nav::X) if self.reset_field().is_some() => return self.reset_focused(),
            Action::Context(id) => {
                if self
                    .panel()?
                    .page
                    .fields
                    .iter()
                    .any(|f| f.key == *id && matches!(f.control, Control::Menu))
                {
                    return self.pointer_field(id, None, shell);
                }
                return None;
            }
            Action::Nav(Nav::Y)
                if self.panel()?.footer(Nav::Y).is_none()
                    && self
                        .panel()?
                        .field()
                        .is_some_and(|f| matches!(f.control, Control::Menu)) =>
            {
                return self.field(None, 0)
            }
            _ => {}
        }
        if self.adjusted_control().is_some() {
            match event {
                Action::Nav(Nav::A | Nav::B) => {
                    self.adjusting = None;
                    return None;
                }
                Action::Nav(n @ (Nav::Left | Nav::Right)) => {
                    return self.field(None, if n == Nav::Right { 1 } else { -1 });
                }
                Action::Nav(_) => return None,
                _ => {}
            }
        } else {
            self.adjusting = None;
        }
        if matches!(event, Action::Nav(Nav::A)) {
            if let Some(n) = self.panel()?.focused_button() {
                event = Action::Nav(n);
            }
        }
        if matches!(event, Action::Nav(Nav::Close))
            && self.role == Role::Import
            && self.panel()?.footer(Nav::Select).is_some()
        {
            event = Action::Nav(Nav::Select);
        }
        match event {
            Action::Nav(n @ (Nav::B | Nav::X | Nav::Y | Nav::Select | Nav::New))
                if self.panel()?.footer(n).is_some() =>
            {
                if n == Nav::Y && y_press.is_none() && self.panel()?.install_action() {
                    return None;
                }
                self.page_shortcut(n, matches!(y_press, Some(YPress::FreshShortcut)))
            }
            Action::Nav(Nav::B) => {
                if let Some(local) = self.local.take() {
                    if let Some(choice) = local.choice {
                        self.local = choice.local_parent.map(|parent| *parent);
                        return None;
                    }
                    return Some(Action::Dismiss);
                }
                self.send(Command::Back);
                None
            }
            Action::Nav(Nav::A) => {
                if let Some(field) = self.adjustable_control() {
                    let page = self.remote.as_ref()?;
                    self.adjusting = Adjustment::start(&page.page, field);
                    return None;
                }
                self.field(None, 0)
            }
            Action::Nav(n) => {
                // Adjacent cells take precedence. Only an unhandled left edge
                // reaches the tab rail, never a modal or an active slider.
                let moved = self.panel_mut()?.step(n);
                if moved && matches!(n, Nav::Up | Nav::Down) {
                    let panel = self.panel()?;
                    if panel.page.metadata_tab(0)
                        && (1..=panel.page.sources).contains(&panel.index)
                        && panel
                            .field()
                            .is_some_and(|f| !f.primary && matches!(f.control, Control::Action))
                    {
                        // Moving over a source selects its cached results. A separate
                        // action in the right column is the only search request.
                        return self.field(None, 0);
                    }
                }
                if shell && n == Nav::Left && !moved {
                    self.w.set_sidebar_focus(SidebarFocus::Tab);
                }
                None
            }
            Action::Wheel(_, dy) => {
                self.pan_sheet(-dy, false);
                None
            }
            Action::Click(id) if id.starts_with("step-") && self.panel()?.page.tabs => {
                let p = &self.panel()?.page;
                if self.local.is_none() && p.accepts(p.revision, &id, "") {
                    return self.submit(p.revision, id, String::new(), true);
                }
                None
            }
            Action::Click(id) => self.pointer_field(&id, None, shell),
            Action::Range(token, amount) => self.pointer_range(&token, amount, shell),
            Action::Change(id, q) => self.pointer_field(&id, q.parse().ok(), shell),
            _ => None,
        }
    }
}
pub fn navigation(name: &str) -> Option<Nav> {
    use Nav::*;
    Some(match name {
        "A" => A,
        "B" => B,
        "X" => X,
        "Y" => Y,
        "Up" | "↑" => Up,
        "Down" | "↓" => Down,
        "Left" | "←" => Left,
        "Right" | "→" => Right,
        "LB" | "Lb" => Lb,
        "RB" | "Rb" => Rb,
        "LT" | "Lt" => Lt,
        "RT" | "Rt" => Rt,
        "Search" => Search,
        "Home" => Home,
        "Power" => Power,
        "New" => New,
        "Close" => Close,
        "Select" => Select,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn control_actions_keep_details_separate_from_device_writes() {
        let action = Field::new("sound", "声音").action();
        assert!(ControlActions::new(&action, false).action);
        assert!(!ControlActions::new(&action.clone().off(true), false).action);
        let detail = ControlActions::new(&action.details("audio"), false);
        assert!(detail.details && !detail.action);

        let mut field = Field::new("wifi", "Wi-Fi").details("network");
        field.control = Control::Read;
        let read_only = ControlActions::new(&field, false);
        assert!(read_only.details && !read_only.toggle && !read_only.action);
        let mut field = field.toggle(true);
        let available = ControlActions::new(&field, false);
        assert!(available.details && available.toggle);
        field.disabled = true;
        let pending = ControlActions::new(&field, false);
        let header = ControlActions::new(&field, true);
        assert!(!pending.details && !pending.toggle);
        assert!(header.details && !header.toggle);

        let mut range = Field::new("volume", "音量").range(0, 100, 5, 20);
        assert!(ControlActions::new(&range, false).adjust);
        range.disabled = true;
        assert!(!ControlActions::new(&range, false).adjust);
        range.disabled = false;
        assert!(!ControlActions::new(&range.range(10, 10, 1, 10), false).adjust);
    }

    #[test]
    fn preview_reader_recombines_the_selected_path_even_on_a_continuation() {
        let mut page = Page::new("preview", "入库预览");
        page.game_preview = Some(GamePreview::default());
        let first = format!("/game/{}/example.nup", "目录".repeat(87));
        page.path("preview-root", "安装位置", std::path::Path::new(&first));
        page.path(
            "preview-entry",
            "启动入口",
            std::path::Path::new("game.nup"),
        );
        let reader = preview_value(&page, &page.fields[1]).unwrap();
        assert_eq!(reader.title, "安装位置");
        assert_eq!(
            reader
                .fields
                .iter()
                .map(|f| format!("{}{}", f.detail, f.value))
                .collect::<String>(),
            first
        );
        page.game_preview = None;
        assert!(preview_value(&page, &page.fields[0]).is_none());
    }

    #[test]
    fn pointer_uses_nearest_legal_tick_including_partial_last_step() {
        for (min, max, step) in [
            (1, 4000, 1),
            (50, 4000, 50),
            (21, 100, 1),
            (0, 41, 1),
            (2, 10, 3),
            (200, 3000, 100),
        ] {
            let field = Field::new("range", "").range(min, max, step, min);
            for i in -10..=1010 {
                let q = i as f32 / 1000.;
                let tick = range_value(min, max, step, min, Some(q), 0).unwrap();
                assert!(field.checked(&tick.to_string()));
                let x = min as f32 + q.clamp(0., 1.) * (max - min) as f32;
                assert!((x - tick as f32).abs() <= step as f32 * 0.5 + 0.001);
            }
        }
        assert_eq!(range_value(2, 10, 3, 5, Some(0.9), 0), Some(10));
        assert_eq!(range_value(1, 4000, 1, 5, Some(0.999), 0), Some(3996));
        assert_eq!(range_value(1, 100, 1, 5, Some(f32::NAN), 0), None);
        assert_eq!(range_value(1, 1, 1, 1, Some(1.), 0), None);
    }

    #[test]
    fn adjustments_align_to_the_declared_scale() {
        for (min, max, step, start, left, right) in [
            (1, 100, 1, 0, 1, 1),
            (0, 100, 5, 37, 35, 40),
            (0, 100, 5, 1, 0, 5),
            (0, 100, 5, 99, 95, 100),
            (2, 10, 3, 10, 8, 10),
            (2, 10, 3, 2, 2, 5),
            (2, 10, 3, 5, 2, 8),
            (i32::MIN, i32::MAX, 1, i32::MAX, i32::MAX - 1, i32::MAX),
        ] {
            for (dir, expected) in [(-1, left), (1, right)] {
                let n = range_value(min, max, step, start, None, dir).unwrap();
                assert_eq!(n, expected);
                assert!(Field::new("range", "")
                    .range(min, max, step, start)
                    .checked(&n.to_string()));
            }
        }
    }
}
