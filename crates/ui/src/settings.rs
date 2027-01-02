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
            map_focus: self.map_focus.backdrop(),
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

    pub fn prepare_management_return(&mut self, revision: u64) -> bool {
        self.management_current(revision)
            && self.finish_tune_for_return()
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
        self.cancel_tune();
        self.cancel_category_preview();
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
            categories: self.categories.take(),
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
        self.set_picker(None);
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
        self.w.set_map_visible(false);
        self.w.set_map_linked(false);
        self.w.set_map_library(false);
        self.w.set_dialog_data(Default::default());
        self.w.set_dropdown_data(Default::default());
        self.w.set_category_data(Default::default());
        self.w.set_detail_data(Default::default());
        self.w.invoke_show_message("".into());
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
    direct: bool,
    preview: Option<Panel>,
}

impl Categories {
    fn new(settings: &SettingsPage) -> Self {
        let mut rail = Panel::new(Self::page(settings));
        rail.locate(settings.active.id());
        Self {
            rail,
            selected: settings.active,
            focused: true,
            direct: false,
            preview: None,
        }
    }

    fn page(settings: &SettingsPage) -> Page {
        Page::new(RAIL_ID, "系统设置").fields(
            settings
                .categories
                .iter()
                .map(|(id, _)| Field::new(id.id(), id.title()).glyph(id.icon())),
        )
    }

    fn target_content(&mut self, page: &Page, previous: Option<&Panel>) {
        // Direct links open the device pane, optionally at a specific row.
        // A replay must not pull the user back out of the rail.
        let Some(nav) = page.settings_navigation else {
            return;
        };
        if nav.movement == SettingsMove::Category {
            self.direct = false;
        }
        if nav.movement != SettingsMove::Open {
            return;
        }
        let device = matches!(
            nav.route,
            SettingsRoute::Category(SettingsCategory::Display | SettingsCategory::Audio)
        );
        let target = page.cursor_request != 0
            && previous.is_none_or(|old| old.has_new_cursor(page))
            && page.field(&page.cursor).is_some_and(|f| !f.disabled);
        if target
            || device
                && page.cursor_request == 0
                && previous.is_none_or(|old| old.page.revision != page.revision)
        {
            self.preview = None;
            self.focused = false;
            self.direct = true;
        }
    }

    fn refresh(&mut self, settings: &SettingsPage) {
        let changed = !self
            .rail
            .page
            .fields
            .iter()
            .map(|f| f.key.as_str())
            .eq(settings.categories.iter().map(|(id, _)| id.id()));
        if changed {
            self.rail.replace(Self::page(settings));
        }
        // A response for an intermediate stop must not steal a later
        // selection. Drop a pending destination if its capability disappeared.
        if self.selected == settings.active {
            self.preview = None;
        } else if self.rail.page.field(self.selected.id()).is_none() {
            self.cancel_preview();
        }
        let reset = self.preview.is_none() && self.selected != settings.active;
        if reset {
            self.selected = settings.active;
        }
        if changed || reset {
            self.rail.locate(self.selected.id());
        }
    }

    fn cancel_preview(&mut self) -> bool {
        if self.preview.take().is_none() {
            return false;
        }
        // Entering a preview never authorizes the previously confirmed sheet.
        self.focused = true;
        true
    }

    fn destination<'a>(
        &self,
        settings: &'a SettingsPage,
    ) -> Option<(SettingsCategory, &'a [Field])> {
        let key = self.rail.field()?.key.as_str();
        settings
            .categories
            .iter()
            .find(|(id, _)| id.id() == key)
            .map(|(id, fields)| (*id, fields.as_slice()))
    }
}

impl Context {
    // A suspended request can be retired by the service without an answer.
    // Keep only the last confirmed sheet when its input generation ends.
    pub(super) fn cancel_category_preview(&mut self) {
        let Some(cats) = &mut self.categories else {
            return;
        };
        self.w.set_settings_crossing(false);
        if cats.cancel_preview() {
            if let Some(settings) = self.remote.as_ref().and_then(|p| p.page.settings.as_ref()) {
                cats.refresh(settings);
            }
        }
    }

    pub(super) fn settings_received(&mut self, next: Option<&Page>) {
        let Some(page) = next else {
            self.categories = None;
            return;
        };
        let Some(settings) = &page.settings else {
            return;
        };
        if !settings
            .categories
            .iter()
            .any(|(id, _)| *id == settings.active)
        {
            self.categories = None;
            return;
        }
        let cats = self
            .categories
            .get_or_insert_with(|| Categories::new(settings));
        let focused = cats.focused;
        cats.target_content(page, self.remote.as_ref());
        cats.refresh(settings);
        if cats.focused != focused
            || page
                .settings_navigation
                .is_some_and(|nav| nav.movement == SettingsMove::Open)
        {
            self.w.set_settings_crossing(false);
        }
    }

    fn current_settings(&self) -> Option<&SettingsPage> {
        if self.local.is_some() || self.edit.is_some() {
            return None;
        }
        self.remote.as_ref()?.page.settings.as_ref()
    }

    pub(crate) fn settings_categories_focused(&self) -> bool {
        self.layout_rail_focused()
            || self.current_settings().is_some()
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

    fn choose_category(&mut self, content: bool) {
        let Some(settings) = self.remote.as_ref().and_then(|p| p.page.settings.as_ref()) else {
            return;
        };
        let Some(cats) = &mut self.categories else {
            return;
        };
        let Some((selected, fields)) = cats.destination(settings) else {
            return;
        };
        self.adjusting = None;
        cats.focused = !content;
        if cats.selected == selected {
            return;
        }
        cats.selected = selected;
        let id = selected.page_id();
        let mut preview = Page::new(&id, "系统设置").fields(fields.iter().cloned());
        if fields.is_empty() {
            preview.note = "正在读取…".into();
        }
        // Reserve the rail width without cloning the other categories or
        // retaining any of their fields in this visual-only panel.
        preview.settings = Some(SettingsPage {
            active: selected,
            categories: Vec::new(),
        });
        let mut preview = Panel::new(preview);
        if let Some(bookmark) = self.memory.get(&(self.task.clone(), id, None)) {
            if let Some(key) = bookmark.restore(&preview.page) {
                preview.locate(&key);
                if let Some(offset) = bookmark.offset {
                    preview.restore_anchor(offset);
                }
            }
        }
        cats.preview = Some(preview);
        self.cancel_scroll(Surface::Sheet);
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
                self.w.set_settings_crossing(false);
                if cats.rail.locate(&action["Settings:".len()..]) {
                    self.choose_category(!self.w.get_settings_wide());
                }
            }
            Action::Gesture(op, _, amount) if op == "categories-wheel" => {
                self.pan_categories(-amount, false);
            }
            Action::Nav(Nav::Up | Nav::Down | Nav::Lt | Nav::Rt) if cats.focused => {
                if let Action::Nav(nav) = event {
                    cats.rail.step(*nav);
                }
                self.choose_category(false);
            }
            Action::Nav(Nav::A | Nav::Right) if cats.focused => {
                self.w.set_settings_crossing(self.w.get_settings_wide());
                cats.focused = false;
            }
            Action::Nav(Nav::B) if cats.focused || cats.direct && self.adjusting.is_none() => {
                self.cancel_category_preview();
                self.send(Command::Back);
            }
            Action::Nav(Nav::B | Nav::Left) if !cats.focused && self.adjusting.is_none() => {
                // As in the sidebar, adjacent cells take priority. Never move
                // the old sheet's cursor underneath a pending visual preview.
                if matches!(event, Action::Nav(Nav::Left))
                    && cats.preview.is_none()
                    && self.remote.as_mut().is_some_and(|p| p.step(Nav::Left))
                {
                    return true;
                }
                self.w.set_settings_crossing(self.w.get_settings_wide());
                cats.focused = true;
                cats.rail.locate(cats.selected.id());
            }
            Action::Click(_) | Action::Range(..) | Action::Context(_) | Action::Change(..) => {
                self.w.set_settings_crossing(false);
                return cats.preview.is_some();
            }
            Action::Wheel(..) => return cats.preview.is_some(),
            Action::Nav(_) => return cats.focused || cats.preview.is_some(),
            _ => return false,
        }
        true
    }

    pub(super) fn pan_categories(&mut self, dy: f32, dragging: bool) -> bool {
        if let Some(moved) = self.pan_layout_rail(dy, dragging) {
            return moved;
        }
        if self.current_settings().is_none() {
            return false;
        }
        let Some(cats) = &mut self.categories else {
            return false;
        };
        let moved = cats.rail.pan(dy, dragging);
        if moved && cats.focused {
            self.choose_category(false);
        }
        moved
    }

    pub(super) fn render_categories(&mut self) -> bool {
        if self
            .underlay
            .as_ref()
            .or(self.remote.as_ref())
            .is_some_and(|p| p.page.layout_library.is_some())
        {
            self.render_layout_rail();
            return false;
        }
        // Local choices and remote confirmations both keep their parent rail.
        let Some(cats) = self.categories.as_mut().filter(|_| {
            self.underlay
                .as_ref()
                .or(self.remote.as_ref())
                .is_some_and(|p| p.page.settings.is_some())
        }) else {
            self.w.set_settings_page(false);
            return false;
        };
        self.w.set_settings_page(true);
        self.w.set_settings_preview(cats.preview.is_some());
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

    fn menu(active: SettingsCategory, ids: &[SettingsCategory]) -> SettingsPage {
        SettingsPage {
            active,
            categories: ids.iter().map(|id| (*id, Vec::new())).collect(),
        }
    }

    #[test]
    fn rail_follows_published_ids_and_reconciles_capability_changes() {
        use SettingsCategory::*;
        let standard = menu(Appearance, &SettingsCategory::ALL[..7]);
        let mut cats = Categories::new(&standard);
        assert_eq!(cats.rail.index, 6);
        assert!(!cats.rail.step(Nav::Down));
        assert!(!cats.rail.locate("developer"));
        let expanded = menu(Appearance, &SettingsCategory::ALL);
        cats.refresh(&expanded);
        assert!(cats.rail.step(Nav::Down));
        assert_eq!(cats.destination(&expanded).unwrap().0, Capture);
        assert!(cats.rail.step(Nav::Down));
        assert_eq!(cats.destination(&expanded).unwrap().0, Developer);
        cats.selected = Developer;
        cats.preview = Some(Panel::default());
        cats.focused = false;
        cats.refresh(&standard);
        assert!(cats.preview.is_none());
        assert!(cats.focused);
        assert_eq!(cats.selected, Appearance);
        assert_eq!(cats.rail.index, 6);
        cats.refresh(&menu(Audio, &[Input, Audio, Network]));
        assert_eq!(cats.rail.index, 1);
        assert!(cats.rail.step(Nav::Down));
        let partial = menu(Audio, &[Input, Audio, Network]);
        assert_eq!(cats.destination(&partial).unwrap().0, Network);
        assert!(cats.destination(&menu(Audio, &[Audio])).is_none());
        cats.refresh(&menu(Audio, &[]));
        assert!(cats.destination(&partial).is_none());
    }

    #[test]
    fn explicit_display_target_focuses_the_editor_only_for_a_fresh_request() {
        use SettingsCategory::*;
        let settings = menu(Display, &[Network, Display, Audio]);
        let mut page = Page::new(Display.page_id(), "系统设置").fields([
            Field::new("device.display.main", "亮度").range(1, 100, 1, 50),
            Field::new("bottom.seconds", "自定义秒数").edit(4),
        ]);
        page.settings = Some(settings.clone());
        page.settings_navigation = Some(SettingsNavigation {
            route: SettingsRoute::Category(Display),
            movement: SettingsMove::Open,
        });
        page.cursor = "bottom.seconds".into();
        page.cursor_request = 10;
        let mut cats = Categories::new(&settings);
        cats.target_content(&page, None);
        assert!(!cats.focused);
        assert!(cats.direct);
        let previous = Panel::new(page.clone());
        assert_eq!(previous.field().unwrap().key, "bottom.seconds");
        cats.focused = true;
        cats.target_content(&page, Some(&previous));
        assert!(cats.focused);
        page.cursor_request += 1;
        cats.target_content(&page, Some(&previous));
        assert!(!cats.focused);
        cats.focused = true;
        page.fields.pop();
        cats.target_content(&page, Some(&previous));
        assert!(cats.focused);
        page.cursor.clear();
        page.cursor_request = 0;
        cats.target_content(&page, None);
        assert!(!cats.focused);
        cats.focused = true;
        page.settings_navigation.as_mut().unwrap().movement = SettingsMove::Replay;
        cats.target_content(&page, None);
        assert!(cats.focused);
        assert!(cats.direct);
        page.settings_navigation.as_mut().unwrap().movement = SettingsMove::Category;
        cats.target_content(&page, None);
        assert!(!cats.direct);
    }

    #[test]
    fn an_intermediate_device_response_does_not_steal_a_later_selection() {
        use SettingsCategory::*;
        let ids = [Network, Display, Audio, Input];
        let mut cats = Categories::new(&menu(Network, &ids));
        assert!(cats.rail.locate(Input.id()));
        cats.selected = Input;
        cats.focused = false;
        cats.preview = Some(Panel::default());
        for active in [Display, Audio] {
            cats.refresh(&menu(active, &ids));
            assert_eq!(cats.selected, Input);
            assert_eq!(cats.rail.index, 3);
            assert!(cats.preview.is_some());
        }
        cats.refresh(&menu(Input, &ids));
        assert!(cats.preview.is_none());
        assert!(!cats.focused);
        assert_eq!(cats.selected, Input);
    }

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
