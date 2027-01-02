use super::*;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct LayoutRail {
    pub(super) rows: Panel,
    focused: bool,
    pub(super) permitted: HashSet<String>,
}

impl LayoutRail {
    pub(super) fn selected<'a>(&self, library: &'a LayoutLibrary) -> Option<&'a LayoutPreview> {
        let id = &self.rows.field()?.key;
        library.presets.iter().find(|preview| preview.key == *id)
    }

    fn refresh(&mut self, page: &mut Page) {
        let library = page.layout_library.as_ref().unwrap();
        // Keep the normal sheet as the sole handler for dropdowns, ranges
        // and toggles. No preset action is reachable by stepping those rows.
        let mut keys = HashSet::from([library.defaults.as_str()]);
        for p in &library.presets {
            keys.extend([p.key.as_str(), &p.more, &p.set_default]);
        }
        keys.remove("");
        let mut actions = HashMap::new();
        let mut ambiguous = false;
        for field in page
            .fields
            .extract_if(.., |f| keys.contains(f.key.as_str()))
        {
            // Never resolve ambiguous references to a working action.
            ambiguous |= actions.insert(field.key.clone(), field).is_some();
        }
        if ambiguous {
            self.permitted.clear();
            self.rows = Panel::default();
            return;
        }
        self.permitted = actions
            .values()
            .filter(|f| f.footer.is_none() && f.control.is_button() && f.checked(""))
            .map(|f| f.key.clone())
            .collect();
        let mut rail = Page::new("settings.categories", &page.title);
        rail.cursor = std::mem::take(&mut page.cursor);
        rail.cursor_request = std::mem::take(&mut page.cursor_request);
        if let Some(field) = actions.remove(&library.defaults) {
            rail.push(field);
        }
        for p in &library.presets {
            if let Some(mut field) = actions.remove(&p.key) {
                if p.set_default.is_empty() {
                    field.value = "默认".into();
                }
                rail.push(field);
            }
        }
        if self.rows.page.fields.is_empty() || self.rows.has_new_cursor(&rail) {
            self.focused = true;
        }
        self.rows.replace(rail);
        if self.selected(library).is_some() {
            self.focused = true;
        }
    }

    fn edit_hint(&self, preset: &LayoutPreview) -> Option<Hint> {
        let field = self.rows.field().filter(|f| f.key == preset.key)?;
        let mut edit = field_hint(Nav::A, field, Emphasis::Normal);
        edit.label = if preset.more.is_empty() {
            "复制并编辑"
        } else {
            "编辑"
        }
        .into();
        edit.disabled = !self.permitted.contains(&field.key);
        Some(edit)
    }

    fn command(&self, page: &Page, nav: Nav) -> Option<Command> {
        let preset = self.selected(page.layout_library.as_ref()?)?;
        let key = match nav {
            Nav::A => &preset.key,
            Nav::X => &preset.set_default,
            Nav::Y => &preset.more,
            _ => return None,
        };
        self.permitted.contains(key).then(|| Command::Field {
            revision: page.revision,
            key: key.to_owned(),
            value: String::new(),
        })
    }
}

impl MapFocus {
    pub(crate) fn receive_library(&mut self, page: &mut Page) {
        let Some(library) = &page.layout_library else {
            return;
        };
        if self.device != library.device {
            self.device = library.device;
            self.face = Face::Front;
            self.remembered = Default::default();
        }
        self.library
            .get_or_insert_with(Default::default)
            .refresh(page);
    }

    pub(crate) fn backdrop(&self) -> Self {
        Self {
            face: self.face,
            device: self.device,
            remembered: self.remembered.clone(),
            library: self.library.as_ref().map(|rail| {
                Box::new(LayoutRail {
                    rows: rail.rows.backdrop(),
                    focused: rail.focused,
                    permitted: HashSet::new(),
                })
            }),
        }
    }
}

impl Context {
    pub(crate) fn layout_rail_focused(&self) -> bool {
        self.local.is_none()
            && self
                .remote
                .as_ref()
                .is_some_and(|p| p.page.layout_library.is_some())
            && self
                .map_focus
                .library
                .as_ref()
                .is_some_and(|rail| rail.focused)
    }

    pub(crate) fn pan_layout_rail(&mut self, dy: f32, dragging: bool) -> Option<bool> {
        let library = self.remote.as_ref()?.page.layout_library.as_ref()?;
        let rail = self.map_focus.library.as_mut()?;
        if self.local.is_some() || self.w.get_map_moving() {
            return Some(false);
        }
        let moved = rail.rows.pan(dy, dragging);
        if moved && rail.selected(library).is_some() {
            rail.focused = true;
            self.adjusting = None;
        }
        Some(moved)
    }

    pub(crate) fn layout_input(&mut self, event: &Action) -> bool {
        if self.local.is_some() {
            return false;
        }
        let Some(panel) = &self.remote else {
            return false;
        };
        if (panel.page.device_map.is_some() || panel.page.layout_library.is_some())
            && self.w.get_map_moving()
        {
            // Back can reverse an opening motion. Ignore all other presses,
            // including another Back while returning to the library.
            return !(panel.page.device_map.is_some() && matches!(event, Action::Nav(Nav::B)));
        }
        let Some(library) = panel.page.layout_library.as_ref() else {
            return false;
        };
        if self.remote_suspended() {
            return true;
        }
        let Some(rail) = self.map_focus.library.as_mut() else {
            return false;
        };
        let nav = match event {
            Action::Custom(key) if key.starts_with("Settings:") => {
                self.adjusting = None;
                self.w.set_settings_crossing(false);
                if rail.rows.locate(&key["Settings:".len()..]) {
                    rail.focused = true;
                }
                return true;
            }
            Action::Gesture(op, _, amount) if op == "categories-wheel" => {
                self.pan_layout_rail(-amount, false);
                return true;
            }
            Action::Nav(Nav::Left | Nav::B) if !rail.focused && self.adjusting.is_none() => {
                self.w.set_settings_crossing(true);
                rail.focused = true;
                return true;
            }
            Action::Nav(n @ (Nav::Up | Nav::Down | Nav::Lt | Nav::Rt)) if rail.focused => {
                rail.rows.step(*n);
                return true;
            }
            Action::Nav(Nav::B) => return false,
            Action::Nav(n) if rail.focused => *n,
            Action::Click(_) | Action::Range(..) | Action::Change(..)
                if rail.selected(library).is_none() =>
            {
                rail.focused = false;
                self.w.set_settings_crossing(false);
                return false;
            }
            _ => return rail.focused,
        };
        if matches!(nav, Nav::A | Nav::Right)
            && rail.rows.field().is_some_and(|f| f.key == library.defaults)
        {
            self.w.set_settings_crossing(true);
            rail.focused = false;
        } else if let Some(command) = rail.command(&panel.page, nav) {
            self.send(command);
        }
        true
    }

    pub(crate) fn layout_hints(&self) -> Vec<Hint> {
        let mut hints = Vec::new();
        let Some(rail) = self.map_focus.library.as_ref() else {
            return hints;
        };
        let Some(page) = self.remote.as_ref().map(|p| &p.page) else {
            return hints;
        };
        let Some(preset) = page
            .layout_library
            .as_ref()
            .and_then(|lib| rail.selected(lib))
        else {
            hints.push(hint(Nav::A, "进入", Emphasis::Normal, false));
            return hints;
        };
        let mut add = |nav, label, key: &str| {
            if !key.is_empty() {
                hints.push(hint(
                    nav,
                    label,
                    Emphasis::Normal,
                    !rail.permitted.contains(key),
                ));
            }
        };
        add(Nav::X, "设为默认", &preset.set_default);
        add(Nav::Y, "更多", &preset.more);
        hints.extend(rail.edit_hint(preset));
        hints
    }

    pub(crate) fn render_layout_rail(&mut self) {
        let Some(rail) = self.map_focus.library.as_mut() else {
            return;
        };
        self.w.set_settings_page(true);
        self.w.set_settings_preview(false);
        self.w.set_categories_focused(rail.focused);
        let mut data = rail.rows.render(
            &mut self.art,
            &self.w,
            false,
            rail.focused,
            self.input_epoch,
        );
        if let Some(field) = rail.rows.field() {
            data.marked = field.key.as_str().into();
        }
        self.w.set_category_data(data);
    }
}

pub(super) fn summary(device: DeviceKind, preset: &LayoutPreview) -> Vec<MapBinding> {
    let mut entries = Vec::new();
    // Row-major order. The stick clicks (L3/R3) are separate bindings.
    for face in Face::ALL {
        for part in parts(device, face).filter(|p| !p.id.is_empty()) {
            if let Some(value) = preset.bindings.iter().find(|b| b.key == part.id) {
                let (priority, label) = match part.id {
                    "layout.stick.left" => (0, "左摇杆"),
                    "layout.stick.right" => (1, "右摇杆"),
                    "layout.button.South" => (2, part.tag()),
                    "layout.button.East" => (3, part.tag()),
                    "layout.button.West" => (4, part.tag()),
                    "layout.button.North" => (5, part.tag()),
                    _ => (6, part.tag()),
                };
                entries.push((
                    priority,
                    MapBinding {
                        label: label.into(),
                        value: value.value.as_str().into(),
                        fn_value: value.fn_value.as_deref().unwrap_or_default().into(),
                    },
                ));
            }
        }
    }
    entries.sort_by_key(|(order, _)| *order);
    entries.into_iter().map(|(_, entry)| entry).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> Page {
        let mut page = Page::new("layout.library", "按键布局管理");
        let mut library = LayoutLibrary {
            defaults: "defaults".into(),
            ..Default::default()
        };
        page.push(Field::new("defaults", "默认设置").action());
        page.push(Field::new("settings", "鼠标").toggle(true));
        for i in 0..98 {
            let key = format!("preset.{i}");
            page.push(Field::new(&key, "预设").child());
            library.presets.push(LayoutPreview {
                key,
                ..Default::default()
            });
        }
        page.revision = 41;
        page.cursor = "preset.95".into();
        page.layout_library = Some(Box::new(library));
        page
    }

    #[test]
    fn preset_shortcuts_keep_the_destination_and_respect_current_permits() {
        let mut rail = LayoutRail::default();
        let mut page = library();
        rail.refresh(&mut page);
        let preset = rail
            .selected(page.layout_library.as_ref().unwrap())
            .unwrap();
        let copy = rail.edit_hint(preset).unwrap();
        assert_eq!(copy.label, "复制并编辑");
        assert_eq!(copy.kind, "link");
        assert!(!copy.disabled);

        let mut custom = library();
        custom.layout_library.as_mut().unwrap().presets[95].more = "more".into();
        let field = custom
            .fields
            .iter_mut()
            .find(|f| f.key == preset.key)
            .unwrap();
        field.control = Control::Jump;
        field.disabled = true;
        rail.refresh(&mut custom);
        let preset = rail
            .selected(custom.layout_library.as_ref().unwrap())
            .unwrap();
        let edit = rail.edit_hint(preset).unwrap();
        assert_eq!(edit.label, "编辑");
        assert_eq!(edit.kind, "jump");
        assert!(edit.disabled);
        assert!(rail.command(&custom, Nav::A).is_none());
    }

    #[test]
    fn only_current_visible_actions_survive_rereads() {
        let mut rail = LayoutRail::default();
        let mut initial = library();
        rail.refresh(&mut initial);
        assert_eq!(initial.fields.len(), 1);
        assert_eq!(initial.fields[0].key, "settings");
        assert_eq!(rail.rows.field().unwrap().key, "preset.95");
        assert_eq!(rail.rows.field().unwrap().control, Control::Link);
        assert_eq!(rail.rows.page.fields[0].control, Control::Action);
        assert!(rail.rows.step(Nav::Down));
        rail.rows.restore_anchor(72.);
        let mut refreshed = library();
        refreshed.revision = 42;
        rail.refresh(&mut refreshed);
        assert_eq!(rail.rows.anchor(), Some(72.));
        assert!(matches!(rail.command(&refreshed, Nav::A),
                Some(Command::Field { revision: 42, key, .. }) if key == "preset.96"));
        for nav in [Nav::X, Nav::Y, Nav::Rb] {
            assert!(rail.command(&refreshed, nav).is_none());
        }
        let mut duplicate = library();
        duplicate.push(Field::new("preset.96", "冲突").action());
        rail.refresh(&mut duplicate);
        assert!(rail.command(&duplicate, Nav::A).is_none());
        assert_eq!(duplicate.fields.len(), 1);
    }
}
