use super::{panel::Choice, Action, Context, Edit, Panel};
use wdeck_protocol::*;

// System values may originate from a finer-grained control. Always send a
// legal neighboring tick, even when the maximum isn't a multiple of step.
fn range_value(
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
        Some(q) if q >= 0.999 => span,
        Some(q) => (span as f64 * f64::from(q.clamp(0., 1.)) / step as f64).round() as i64 * step,
        None if delta < 0 => (current - 1).max(0) / step * step,
        None => (current / step + 1) * step,
    };
    Some((base + position.min(span)) as i32)
}

#[derive(PartialEq)]
enum Scale {
    Range(i32, i32, i32),
    Choice(Vec<String>),
}
pub(crate) struct Adjustment {
    page: String,
    field: String,
    generation: u64,
    scale: Scale,
}
impl Adjustment {
    fn start(page: &Page, field: &Field) -> Option<Self> {
        let scale = match &field.control {
            Control::Range { min, max, step, .. } => Scale::Range(*min, *max, *step),
            Control::Choice { items, .. } => Scale::Choice(items.clone()),
            _ => return None,
        };
        Some(Self {
            page: page.id.clone(),
            field: field.key.clone(),
            generation: field.control_generation,
            scale,
        })
    }
    fn matches(&self, page: &Page, field: &Field) -> bool {
        self.page == page.id
            && self.field == field.key
            && self.generation == field.control_generation
            && match (&self.scale, &field.control) {
                (Scale::Range(a, b, c), Control::Range { min, max, step, .. }) => {
                    (a, b, c) == (min, max, step)
                }
                (Scale::Choice(old), Control::Choice { items, .. }) => old == items,
                _ => false,
            }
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
    fn edit_key(&mut self, i: usize) -> Option<Action> {
        match i {
            35 => {
                let value = self.w.get_value().to_string();
                if value.chars().count() > self.editor_limit || value.chars().any(char::is_control)
                {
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
                    }) => self.submit(revision, key, value, remote),
                    Some(Edit::Custom(key)) => Some(Action::Change(key, value)),
                    None => None,
                }
            }
            48 => {
                self.end_edit();
                None
            }
            _ => {
                self.keyboard.type_key(i, &self.w);
                None
            }
        }
    }
    fn field(&mut self, amount: Option<f32>, delta: i32) -> Option<Action> {
        let remote = self.local.is_none();
        let input_epoch = self.input_epoch;
        let p = self.panel_mut()?;
        let revision = p.page.revision;
        let field = p.field()?.clone();
        if field.disabled {
            return None;
        }
        let key = field.key.clone();
        if let Some(choice) = p.choice.take() {
            let value = p.index.to_string();
            self.local = None;
            return self.submit(choice.revision, choice.field, value, choice.remote);
        }
        let value = match field.control {
            Control::Read | Control::Path | Control::Progress { .. } => return None,
            Control::Text { secret, limit } => {
                self.editor(
                    &field.label,
                    &field.value,
                    limit,
                    secret,
                    Edit::Field {
                        key,
                        remote,
                        revision,
                    },
                );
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
            Control::Choice { items, index } => {
                if items.is_empty() {
                    return None;
                }
                if delta != 0 {
                    (index as i32 + delta)
                        .rem_euclid(items.len() as i32)
                        .to_string()
                } else {
                    let mut sub = Panel::new(
                        Page::new("choice", field.label)
                            .style(Style::Dialog)
                            .fields(items.into_iter().enumerate().map(|(i, s)| {
                                Field::new(i.to_string(), s)
                                    .value(if index == i { "✓" } else { "" })
                                    .action()
                            })),
                    );
                    sub.index = index.min(sub.page.fields.len() - 1);
                    sub.choice = Some(Choice {
                        field: key,
                        revision,
                        remote,
                    });
                    self.local = Some(sub);
                    return None;
                }
            }
            _ => String::new(),
        };
        if !remote && self.local.is_some() {
            self.local = None;
            return Some(Action::Change(key, value));
        }
        self.submit(revision, key, value, remote)
    }

    fn write_range(&mut self, field: &Field, next: i32) -> Option<Action> {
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
            || (self.shell_panel() && self.w.get_on_rail())
            || self.settings_categories_focused()
            || self.settings_waiting()
        {
            return None;
        }
        let panel = self.panel()?;
        let field = panel.field()?;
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

    fn page_shortcut(&mut self, nav: Nav) -> Option<Action> {
        let (revision, key) = self
            .panel()?
            .footer_command(nav, std::time::Instant::now())?;
        let remote = self.local.take().is_none();
        self.submit(revision, key, String::new(), remote)
    }
    fn pointer_field(&mut self, id: &str, amount: Option<f32>, shell: bool) -> Option<Action> {
        self.adjusting = None;
        if !self.panel_mut()?.locate(id) {
            return None;
        }
        self.focus_settings_content();
        if shell {
            self.w.set_on_rail(false);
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
        self.role == Role::Shell
            && !self.w.get_wide_editor()
            && self.local.is_none()
            && self
                .remote
                .as_ref()
                .is_some_and(|panel| !panel.page.dialog())
    }

    pub fn is_adjustable(field: &Field) -> bool {
        !field.disabled
            && match &field.control {
                Control::Range { min, max, step, .. } => min < max && *step > 0,
                Control::Choice { items, .. } => !items.is_empty(),
                _ => false,
            }
    }

    pub fn adjustable_control(&self) -> Option<&Field> {
        if self.local.is_some()
            || self.settings_waiting()
            || self.settings_categories_focused()
            || self.shell_panel() && self.w.get_on_rail()
        {
            return None;
        }
        let panel = self.remote.as_ref()?;
        panel.field().filter(|field| {
            !panel.page.dialog()
                && (self.shell_panel() || matches!(field.control, Control::Range { .. }))
                && Self::is_adjustable(field)
        })
    }

    pub fn adjusted_control(&self) -> Option<&Field> {
        let current = self.adjusting.as_ref()?;
        let field = self.adjustable_control()?;
        current
            .matches(&self.remote.as_ref()?.page, field)
            .then_some(field)
    }

    pub(crate) fn pan_sheet(&mut self, dy: f32, dragging: bool) -> bool {
        self.adjusting = None;
        self.panel_mut()
            .is_some_and(|panel| panel.pan(dy, dragging))
    }

    pub(crate) fn filter(&mut self, mut event: Action) -> Option<Action> {
        if matches!(event, Action::Dismiss | Action::Context(_)) {
            self.adjusting = None;
        }
        if matches!(
            event,
            Action::Receive(_) | Action::Render | Action::Resize | Action::Dismiss
        ) {
            return Some(event);
        }
        if let Action::Custom(text) = &event {
            event = match text.as_str() {
                "Accept" if self.edit.is_some() => return self.edit_key(35),
                "Exit" => {
                    self.adjusting = None;
                    return Some(event);
                }
                "Dismiss" => {
                    self.adjusting = None;
                    self.end_edit();
                    self.local = None;
                    self.send(if self.role == Role::Shell {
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
                        return self.page_shortcut(Nav::X);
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
            match event {
                Action::Nav(n) => {
                    if !self.w.get_editor_keys()
                        && matches!(n, Nav::A | Nav::Up | Nav::Down | Nav::Left | Nav::Right)
                    {
                        self.w.set_editor_keys(true);
                        return None;
                    }
                    let i = self.keyboard.navigate(n, &self.w)?;
                    return self.edit_key(i);
                }
                Action::Key(i, true) => return self.edit_key(i),
                _ => return None,
            }
        }
        if let Action::Nav(Nav::Home) = event {
            self.adjusting = None;
            self.send(Command::Home);
            return None;
        }
        if self.panel().is_none() {
            return Some(event);
        }
        if self.map_input(&event) {
            return None;
        }
        if let Action::Nav(n @ (Nav::Lb | Nav::Rb)) = event {
            if self.panel()?.footer(n).is_some() {
                return self.page_shortcut(n);
            }
        }
        let shell = self.shell_panel();
        let rail = shell && self.w.get_on_rail();
        if shell
            && (matches!(event, Action::Tab(_) | Action::Nav(Nav::Lb | Nav::Rb))
                || (rail && matches!(event, Action::Nav(_))))
        {
            self.adjusting = None;
            return Some(event);
        }
        if self.settings_input(&event) {
            return None;
        }
        if shell {
            let detail = match &event {
                Action::Custom(action) => action.strip_prefix("Details:"),
                Action::Nav(Nav::Y) if !rail && self.adjusting.is_none() => self
                    .remote
                    .as_ref()?
                    .field()
                    .map(|field| field.key.as_str()),
                _ => None,
            }
            .and_then(|key| {
                let page = &self.remote.as_ref()?.page;
                let field = page.field(key)?;
                (!field.details.is_empty()).then(|| (page.revision, key.to_owned()))
            });
            if let Some((revision, key)) = detail {
                self.remote.as_mut()?.locate(&key);
                self.adjusting = None;
                self.w.set_on_rail(false);
                self.send(Command::Details { revision, key });
                return None;
            }
        }
        // Context requests only open declared menus. Never translate a
        // right click into activation of an arbitrary control or operation.
        match &event {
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
        match event {
            Action::Nav(n @ (Nav::B | Nav::X | Nav::Y)) if self.panel()?.footer(n).is_some() => {
                self.page_shortcut(n)
            }
            Action::Nav(Nav::B) => {
                if self.local.take().is_some() {
                    return Some(Action::Dismiss);
                }
                if shell && self.remote.as_ref().is_some_and(|p| p.page.shelf_root()) {
                    return Some(Action::Nav(Nav::B));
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
            Action::Nav(n @ (Nav::Left | Nav::Right)) => {
                if !shell && self.panel()?.has_siblings() {
                    self.panel_mut()?.step(n);
                    return None;
                }
                if self
                    .panel()?
                    .field()
                    .is_some_and(|f| matches!(f.control, Control::Range { .. }))
                {
                    return None;
                }
                if self
                    .panel()?
                    .field()
                    .is_some_and(|f| matches!(f.control, Control::Choice { .. }))
                {
                    if shell || self.settings_content_focused() {
                        return None;
                    }
                    return self.field(None, if n == Nav::Right { 1 } else { -1 });
                }
                self.panel_mut()?.step(n);
                None
            }
            Action::Nav(n) => {
                self.panel_mut()?.step(n);
                None
            }
            Action::Wheel(_, dy) => {
                self.pan_sheet(-dy, false);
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
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adjustments_align_to_the_declared_scale() {
        for (min, max, step, start, left, right) in [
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
