use super::*;

const RAIL_ID: &str = "settings.categories";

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

    pub(super) fn settings_content_focused(&self) -> bool {
        self.current_settings().is_some() && !self.settings_categories_focused()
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
            .get(&id)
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
