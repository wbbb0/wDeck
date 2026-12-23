use super::{panel::Choice, Action, Context, Edit, Panel};
use wdeck_protocol::*;

impl Context {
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
        let p = self.panel_mut()?;
        let revision = p.page.revision;
        let field = p.field()?.clone();
        if field.disabled {
            return None;
        }
        let key = field.key;
        if let Some(choice) = p.choice.take() {
            let value = p.index.to_string();
            self.local = None;
            return self.submit(choice.revision, choice.field, value, choice.remote);
        }
        let value = match field.control {
            Control::Read | Control::Progress { .. } => return None,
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
                if min >= max || step <= 0 {
                    return None;
                }
                let x = if let Some(q) = amount {
                    let n = ((max - min) as f32 * q.clamp(0., 1.) / step as f32).round() as i32;
                    if q >= 0.999 {
                        max
                    } else {
                        min + n * step
                    }
                } else {
                    let d = if delta == 0 { 1 } else { delta };
                    value.saturating_add(d * step)
                };
                x.clamp(min, max).to_string()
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
    pub(crate) fn filter(&mut self, mut event: Action) -> Option<Action> {
        if matches!(
            event,
            Action::Receive(_) | Action::Render | Action::Resize | Action::Dismiss
        ) {
            return Some(event);
        }
        if let Action::Custom(text) = &event {
            event = match text.as_str() {
                "Accept" if self.edit.is_some() => return self.edit_key(35),
                "Exit" => return Some(event),
                "Dismiss" => {
                    self.end_edit();
                    self.local = None;
                    self.send(if self.role == Role::Shell {
                        Command::Quick
                    } else {
                        Command::Back
                    });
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
                    let i = self.keyboard.navigate(n, &self.w)?;
                    return self.edit_key(i);
                }
                Action::Key(i, true) => return self.edit_key(i),
                _ => return None,
            }
        }
        if let Action::Nav(Nav::Home) = event {
            self.send(Command::Home);
            return None;
        }
        if self.panel().is_none() {
            return Some(event);
        }
        let shell = self.role == Role::Shell
            && self.local.is_none()
            && !self.remote.as_ref().is_some_and(|p| p.page.dialog());
        let rail = shell && self.w.get_on_rail();
        if shell
            && (matches!(event, Action::Tab(_) | Action::Nav(Nav::Lb | Nav::Rb))
                || (rail && matches!(event, Action::Nav(_))))
        {
            return Some(event);
        }
        match event {
            Action::Nav(Nav::B) => {
                if self.local.take().is_some() {
                    return Some(Action::Dismiss);
                }
                if shell
                    && self
                        .remote
                        .as_ref()
                        .is_some_and(|p| p.page.id.starts_with("rail."))
                {
                    return Some(Action::Nav(Nav::B));
                }
                self.send(Command::Back);
                None
            }
            Action::Nav(Nav::A) => self.field(None, 0),
            Action::Nav(Nav::X) => {
                let next = self.panel()?.page.primary.clone();
                if !next.is_empty()
                    && self
                        .panel()?
                        .page
                        .fields
                        .iter()
                        .any(|f| f.key == next && !f.disabled)
                {
                    self.panel_mut()?.locate(&next);
                    return self.field(None, 0);
                }
                if self.panel().is_some_and(|p| {
                    !p.page.secondary.is_empty()
                        && p.page.fields.iter().any(|f| f.key == "secondary")
                }) {
                    self.panel_mut()?.locate("secondary");
                    return self.field(None, 0);
                }
                None
            }
            Action::Nav(n @ (Nav::Left | Nav::Right)) => {
                if self.panel()?.field().is_some_and(|f| {
                    matches!(f.control, Control::Choice { .. } | Control::Range { .. })
                }) {
                    return self.field(None, if n == Nav::Right { 1 } else { -1 });
                }
                if !self.panel_mut()?.step(n) && shell && n == Nav::Left {
                    return Some(Action::Nav(n));
                }
                None
            }
            Action::Nav(n) => {
                self.panel_mut()?.step(n);
                None
            }
            Action::Wheel(_, dy) => {
                self.panel_mut()?
                    .step(if dy > 0. { Nav::Up } else { Nav::Down });
                None
            }
            Action::Click(id) => {
                if self.panel_mut()?.locate(&id) {
                    if shell {
                        self.w.set_on_rail(false);
                    }
                    self.field(None, 0)
                } else {
                    None
                }
            }
            Action::Change(id, q) => {
                if self.panel_mut()?.locate(&id) {
                    self.field(q.parse().ok(), 0)
                } else {
                    None
                }
            }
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
