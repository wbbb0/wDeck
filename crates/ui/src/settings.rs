use super::*;

const RAIL_ID: &str = "settings.categories";

/// A parked management sheet is never rendered or dispatched directly. It
/// participates only in set_page's reconciliation with a fresh projection.
#[derive(Default)]
pub struct SettingsSnapshot {
    sheet: Option<Panel>,
    underlay: Option<Panel>,
    choice: Option<Panel>,
    categories: Option<Categories>,
    map_focus: device_map::MapFocus,
    draft: Option<(Edit, SharedString)>,
}

impl SettingsSnapshot {
    /// Supply only a visual parent to a new dialog. Back still requires the
    /// service to issue a fresh projection for the original history entry.
    pub fn behind_dialog(&self, dialog: &Page) -> Option<Self> {
        let target = dialog.management_navigation.as_ref()?;
        if !dialog.dialog() || !matches!(target.movement, SettingsMove::Open | SettingsMove::Push) {
            return None;
        }
        let parent = self.underlay.as_ref().or(self.sheet.as_ref())?;
        let source = parent.page.management_navigation.as_ref()?;
        if source.task != target.task || parent.page.dialog() || !parent.can_park() {
            return None;
        }
        Some(Self {
            underlay: Some(parent.backdrop()),
            ..Self::default()
        })
    }
}

impl Context {
    pub fn staging_management(&self) -> bool {
        self.role.is_management() && self.frame.pending()
    }

    pub fn settings_dirty(&self) -> bool {
        self.edit.is_some()
            || self.local.is_some()
            || self.remote.as_ref().is_some_and(|p| {
                p.page.dialog() || matches!(p.page.id.as_str(), "proxy.profile" | "proxy.exception")
            })
    }

    pub fn management_can_return(&self, revision: u64) -> bool {
        self.management_current(revision)
            && self.local.is_none()
            && self.edit.is_none()
            && self.adjusting.is_none()
            && !self.settings_waiting()
    }

    pub(super) fn management_current(&self, revision: u64) -> bool {
        self.active
            && !self.remote_suspended()
            && self
                .remote
                .as_ref()
                .is_some_and(|p| p.page.revision == revision && self.bound_to_task(&p.page))
    }

    pub fn park_settings(&mut self) -> SettingsSnapshot {
        self.cancel_order();
        let mut sheet = self.remote.take().filter(Panel::can_park);
        let mut underlay = self.underlay.take().filter(Panel::can_park);
        let draft = self
            .edit
            .take()
            .filter(|e| {
                sheet.is_some()
                    && !self.w.get_secret()
                    && matches!(e, Edit::Field { remote: true, .. })
            })
            .map(|e| (e, self.w.get_value()));
        let choice = self.local.take().filter(|p| {
            sheet.is_some() && p.choice.as_ref().is_some_and(|c| c.local_parent.is_none())
        });
        // Never attach a private dialog's draft or menu to its public parent.
        if sheet.is_none() {
            sheet = underlay.take();
        }
        SettingsSnapshot {
            sheet,
            underlay,
            choice,
            categories: self.categories.take().map(|mut categories| {
                categories.preview = categories.preview.filter(Panel::can_park);
                categories
            }),
            map_focus: std::mem::take(&mut self.map_focus),
            draft,
        }
    }

    fn detach_management(&mut self) {
        self.input_epoch = self.input_epoch.saturating_add(1);
        self.invalidate_dialog_press();
        self.cancel_scroll(Surface::Sheet);
        self.cancel_scroll(Surface::Categories);
        self.last_y = None;
        self.end_adjustment();
        self.clear();
        self.remote = None;
        self.underlay = None;
        self.categories = None;
        self.map_focus = Default::default();
    }

    /// Do not leave the previous task's display models in the shared window
    /// while waiting for its successor's projection.
    pub fn clear_management(&mut self) {
        self.detach_management();
        self.w.set_editor_title("".into());
        self.w.set_data(Default::default());
        self.w.set_map_data(Default::default());
        self.w.set_dialog_data(Default::default());
        self.w.set_dropdown_data(Default::default());
        self.w.set_category_data(Default::default());
        self.w.set_detail_data(Default::default());
        self.w.set_message("".into());
    }

    pub fn forget_management(&mut self, task: &str) {
        self.memory.retain(|(owner, _, _), _| owner != task);
        self.revoked_through.remove(task);
        if self.task == task {
            self.clear_management();
        }
    }

    pub fn restore_settings(&mut self, saved: Option<SettingsSnapshot>, page: Option<Page>) {
        let Some(page) = page else {
            self.clear_management();
            return;
        };
        // set_page must never reject a projection *after* the old sheet has
        // been attached. Only that projection can make a field interactive.
        if !self.accepts_page(&page)
            || saved
                .as_ref()
                .and_then(|s| s.sheet.as_ref())
                .is_some_and(|old| old.page.revision > page.revision)
        {
            return;
        }
        self.detach_management();
        let mut value = None;
        if let Some(saved) = saved {
            self.remote = saved.sheet;
            self.underlay = saved.underlay;
            self.categories = saved.categories;
            self.map_focus = saved.map_focus;
            if self.remote.is_some() {
                self.local = saved.choice;
                if let Some((edit, text)) = saved.draft {
                    self.edit = Some(edit);
                    value = Some(text);
                }
            }
        }
        self.set_page(Some(page));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(task: &str, id: u64) -> Page {
        let mut page = Page::new(format!("entry-{id}"), "页面");
        page.revision = id + 40;
        page.management_navigation = Some(ManagementNavigation {
            task: task.into(),
            entry: id,
            movement: SettingsMove::Push,
        });
        page
    }

    #[test]
    fn dialog_background_is_visual_only_and_confined_to_one_task() {
        let mut full = Panel::new(entry("a", 1).fields([
            Field::new("first", "首行"),
            Field::new("next", "次行"),
            Field::new("back", "返回").cancel(),
        ]));
        assert!(full.locate("next"));
        let saved = SettingsSnapshot {
            sheet: Some(full),
            choice: Some(Panel::new(Page::new("choice", "菜单"))),
            ..Default::default()
        };
        let dialog = entry("a", 2).style(Style::Confirm);
        let view = saved.behind_dialog(&dialog).unwrap();
        assert!(view.sheet.is_none() && view.choice.is_none() && view.draft.is_none());
        let visual = view.underlay.as_ref().unwrap();
        assert_eq!(visual.page.revision, 0);
        assert_eq!(visual.field().unwrap().key, "next");
        assert!(visual.footer(Nav::B).is_some());
        assert_eq!(saved.sheet.as_ref().unwrap().page.revision, 41);
        assert!(saved.behind_dialog(&entry("a", 3)).is_none());
        assert!(saved
            .behind_dialog(&entry("b", 2).style(Style::Confirm))
            .is_none());
        assert!(view
            .behind_dialog(&entry("a", 3).style(Style::Dialog))
            .is_some());
        let mut replay = dialog.clone();
        replay.management_navigation.as_mut().unwrap().movement = SettingsMove::Replay;
        assert!(saved.behind_dialog(&replay).is_none());
        for page in [
            entry("a", 1).fields([Field::new("password", "密码").password()]),
            entry("a", 1).style(Style::Confirm),
        ] {
            let private = SettingsSnapshot {
                sheet: Some(Panel::new(page)),
                ..Default::default()
            };
            assert!(private.behind_dialog(&dialog).is_none());
        }
    }
}
