use super::*;

const RAIL_ID: &str = "settings.categories";

/// A parked Settings sheet is never rendered or dispatched directly. It
/// participates only in set_page's reconciliation with a fresh projection.
#[derive(Default)]
pub struct SettingsSnapshot {
    sheet: Option<Panel>,
    choice: Option<Panel>,
    categories: Option<Categories>,
    draft: Option<(Edit, SharedString)>,
}

impl Context {
    pub fn staging_settings(&self) -> bool {
        self.role == Role::App(ManagementKind::Settings) && self.frame.pending()
    }

    pub fn settings_dirty(&self) -> bool {
        self.edit.is_some()
            || self.local.is_some()
            || self.remote.as_ref().is_some_and(|p| {
                p.page.dialog() || matches!(p.page.id.as_str(), "proxy.profile" | "proxy.exception")
            })
    }

    pub fn park_settings(&mut self) -> SettingsSnapshot {
        self.cancel_order();
        let draft = self
            .edit
            .take()
            .filter(|e| !self.w.get_secret() && matches!(e, Edit::Field { remote: true, .. }))
            .map(|e| (e, self.w.get_value()));
        let choice = self.local.take().filter(|p| p.choice.is_some());
        // Never park a private challenge, dialog or its authorization.
        let sheet = self
            .remote
            .take()
            .filter(|p| {
                !p.page.dialog()
                    && !p
                        .page
                        .fields
                        .iter()
                        .any(|f| matches!(f.control, Control::Text { secret: true, .. }))
            })
            .or_else(|| self.underlay.take());
        SettingsSnapshot {
            sheet,
            choice,
            categories: self.categories.take(),
            draft,
        }
    }

    pub fn restore_settings(&mut self, saved: Option<SettingsSnapshot>, page: Option<Page>) {
        self.invalidate_dialog_press();
        self.cancel_scroll(Surface::Sheet);
        self.clear();
        self.remote = None;
        self.underlay = None;
        self.categories = None;
        let mut value = None;
        if let Some(saved) = saved {
            self.remote = saved.sheet;
            self.categories = saved.categories;
            if self.remote.is_some() {
                self.local = saved.choice;
                if let Some((edit, text)) = saved.draft {
                    self.edit = Some(edit);
                    value = Some(text);
                }
            }
        }
        if page.is_some() {
            self.set_page(page);
        } else {
            // Rollback may restore a sheet for display while inactive. It can
            // only accept input after Session has issued a new revision.
            debug_assert!(!self.active);
            if let Some(sheet) = &self.remote {
                self.revoked_through =
                    Some(self.revoked_through.unwrap_or(0).max(sheet.page.revision));
            }
        }
        // Only services that renewed the same non-private edit may receive
        // this draft. The keyboard always gets a new local editor token.
        let Some(value) = value else { return };
        let Some(edit) = self.edit.take() else { return };
        let Edit::Field { key, .. } = &edit else {
            return;
        };
        let Some(field) = self
            .remote
            .as_ref()
            .and_then(|p| p.page.field(key))
            .filter(|f| !f.disabled)
            .cloned()
        else {
            return;
        };
        if let Control::Text {
            secret: false,
            limit,
        } = field.control
        {
            self.editor(&field.label, &value, limit, false, edit);
        }
    }
}

pub(super) struct Categories {
    rail: Panel,
    selected: SettingsCategory,
    focused: bool,
    preview: Option<Panel>,
}

impl Categories {
    fn new(active: SettingsCategory) -> Self {
        let mut rail = Panel::new(Page::new(RAIL_ID, "系统设置").fields(
            SettingsCategory::ALL.map(|id| Field::new(id.id(), id.title()).glyph(id.icon())),
        ));
        rail.locate(active.id());
        Self {
            rail,
            selected: active,
            focused: true,
            preview: None,
        }
    }

    fn selected_row(&self) -> SettingsCategory {
        SettingsCategory::ALL[self.rail.index]
    }
}

impl Context {
    pub(super) fn settings_received(&mut self, next: Option<&Page>) {
        if let Some(page) = next {
            if let Some(settings) = &page.settings {
                let cats = self
                    .categories
                    .get_or_insert_with(|| Categories::new(settings.active));
                if cats.selected == settings.active {
                    cats.preview = None;
                } else if cats.preview.is_none() {
                    cats.selected = settings.active;
                    cats.rail.locate(settings.active.id());
                }
            }
        } else {
            self.categories = None;
        }
    }

    fn current_settings(&self) -> Option<&SettingsPage> {
        if self.local.is_some() || self.edit.is_some() {
            return None;
        }
        self.remote.as_ref()?.page.settings.as_ref()
    }

    pub(crate) fn settings_categories_focused(&self) -> bool {
        self.current_settings().is_some()
            && self.categories.as_ref().is_some_and(|cats| cats.focused)
    }

    pub(super) fn settings_waiting(&self) -> bool {
        self.current_settings().is_some()
            && self
                .categories
                .as_ref()
                .is_some_and(|cats| cats.preview.is_some())
    }

    pub(super) fn focus_settings_content(&mut self) {
        if self.current_settings().is_some() {
            if let Some(cats) = &mut self.categories {
                cats.focused = false;
            }
        }
    }

    fn choose_category(&mut self, selected: SettingsCategory, content: bool) {
        let Some(template) = self.current_settings().cloned() else {
            return;
        };
        let Some(cats) = &mut self.categories else {
            return;
        };
        cats.focused = !content;
        if cats.selected == selected {
            return;
        }
        cats.selected = selected;
        let Some((_, fields)) = template
            .categories
            .iter()
            .find(|(category, _)| *category == selected)
        else {
            return;
        };
        let id = format!("settings.{}", selected.id());
        let mut preview = Page::new(&id, "系统设置").fields(fields.clone());
        if let Some(key) = self
            .memory
            .get(&(self.task.clone(), id.clone(), None))
            .and_then(|bookmark| bookmark.restore(&preview))
        {
            preview.cursor = key;
        }
        preview.settings = Some(template);
        cats.preview = Some(Panel::new(preview));
        self.adjusting = None;
        self.send(Command::SettingsCategory(selected));
    }

    pub(super) fn settings_input(&mut self, event: &Action) -> bool {
        if self.current_settings().is_none() {
            return false;
        }
        let Some(cats) = &mut self.categories else {
            return false;
        };
        match event {
            Action::Custom(action) if action.starts_with("Settings:") => {
                if cats.rail.locate(&action["Settings:".len()..]) {
                    let id = cats.selected_row();
                    self.choose_category(id, !self.w.get_settings_wide());
                }
            }
            Action::Gesture(op, _, amount) if op == "categories-wheel" => {
                self.pan_categories(-amount, false);
            }
            Action::Nav(Nav::Up | Nav::Down | Nav::Lt | Nav::Rt) if cats.focused => {
                if let Action::Nav(nav) = event {
                    cats.rail.step(*nav);
                }
                let id = cats.selected_row();
                self.choose_category(id, false);
            }
            Action::Nav(Nav::A) if cats.focused => {
                cats.focused = false;
            }
            Action::Nav(Nav::B) if !cats.focused && self.adjusting.is_none() => {
                cats.focused = true;
                cats.rail.locate(cats.selected.id());
            }
            Action::Nav(Nav::B) if cats.focused => {
                self.send(Command::Back);
            }
            Action::Wheel(..) => return self.settings_waiting(),
            Action::Click(_) | Action::Range(..) | Action::Context(_) => {
                return self.settings_waiting();
            }
            Action::Nav(_) => return cats.focused || cats.preview.is_some(),
            _ => return false,
        }
        true
    }

    pub(super) fn pan_categories(&mut self, dy: f32, dragging: bool) -> bool {
        if self.current_settings().is_none() {
            return false;
        }
        let Some(cats) = &mut self.categories else {
            return false;
        };
        let moved = cats.rail.pan(dy, dragging);
        if moved && cats.focused {
            let id = cats.selected_row();
            self.choose_category(id, false);
        }
        moved
    }

    pub(super) fn render_categories(&mut self) -> bool {
        // Keep the settings arrangement behind a local choice dialog.
        let Some(cats) = self.categories.as_mut().filter(|_| {
            self.remote
                .as_ref()
                .is_some_and(|p| p.page.settings.is_some())
        }) else {
            self.w.set_settings_page(false);
            return false;
        };
        self.w.set_settings_page(true);
        self.w.set_categories_focused(cats.focused);
        self.w
            .set_setting_category_title(cats.selected.title().into());
        let mut rail = cats.rail.render(
            &mut self.art,
            &self.w,
            false,
            cats.focused,
            self.input_epoch,
        );
        rail.marked = cats.selected.id().into();
        self.w.set_category_data(rail);
        if let Some(preview) = &mut cats.preview {
            self.w.set_data(preview.render(
                &mut self.art,
                &self.w,
                false,
                !cats.focused,
                self.input_epoch,
            ));
            true
        } else {
            false
        }
    }
}
