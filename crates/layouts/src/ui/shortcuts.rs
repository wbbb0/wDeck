use super::*;
use wdeck_input::{valid_application_id, SystemAction};

const PAGE_SIZE: usize = 48;

#[derive(Default, Debug)]
pub(super) struct Applications {
    // The session supplies display names in catalog order. Keep no launch metadata.
    rows: Vec<(String, String)>,
    positions: std::collections::HashMap<String, usize>,
    duplicates: std::collections::HashSet<String>,
}

#[derive(Clone, Debug)]
pub(super) enum PickerSource {
    Mapping(BindingSource),
    Instruction(Instruction),
}

impl PickerSource {
    pub(super) fn back(&self) -> View {
        match self {
            Self::Mapping(source) => View::Binding(*source, BindingTab::System),
            Self::Instruction(entry) => View::DirectionTarget(entry.clone()),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Picker {
    pub(super) source: PickerSource,
    anchor: Option<String>,
    // Directions stay local to the host. Keep the displayed ordering until
    // this picker closes, but always use the current catalog for authority.
    pub(super) frozen: Option<std::sync::Arc<Applications>>,
}

impl Applications {
    pub(super) fn title(&self, id: &str) -> String {
        if let Some(index) = self.positions.get(id) {
            let title = &self.rows[*index].1;
            if title.is_empty() {
                return id.into();
            }
            return if self.duplicates.contains(title) {
                format!("{id} · {title}")
            } else {
                title.clone()
            };
        }
        let name = if id == wdeck_protocol::SYSTEM_MONITOR_ID {
            "系统监视器"
        } else {
            id
        };
        format!("暂不可用 · {name}")
    }

    // A missing target may survive unchanged at its original position. Moving
    // it to a new key, or picking it just before a rescan, is a new binding.
    pub(super) fn validate_changes(&self, draft: &Draft) -> Result<()> {
        // The first edit materializes the whole inherited direction table.
        // Missing targets carried over from it are not new user selections.
        let mut original = draft.original.clone();
        if draft.patch.directions.is_some() && original.directions.is_none() {
            original.directions = Some(draft.lower.directions.clone());
        }
        let valid = draft
            .patch
            .new_applications_available(&original, |id| self.positions.contains_key(id));
        valid.then_some(()).ok_or(LayoutError::Missing)
    }
}

impl Layouts {
    pub fn needs_application_catalog(&self) -> bool {
        self.applications.rows.is_empty() && matches!(self.view, View::Closed)
    }

    pub fn refresh_applications(
        &mut self,
        db: &Connection,
        rows: impl IntoIterator<Item = (String, String)>,
    ) -> Result<LayoutEffect> {
        let mut next = Applications::default();
        for (id, title) in rows {
            if !valid_application_id(&id) || next.positions.contains_key(&id) {
                continue;
            }
            next.positions.insert(id.clone(), next.rows.len());
            // One application can appear on many keys across all 98 previews.
            // Limit the display title, retaining the complete ID for authority.
            let mut title = title;
            if let Some((end, _)) = title.char_indices().nth(100) {
                title.truncate(end);
                title.push('…');
            }
            next.rows.push((id, title));
        }
        if self.applications.rows == next.rows {
            return Ok(LayoutEffect::default());
        }
        let mut seen = std::collections::HashSet::new();
        for (_, title) in &next.rows {
            if !seen.insert(title) {
                next.duplicates.insert(title.clone());
            }
        }
        if let View::Applications(picker) = &mut self.view {
            if !self.applications.rows.is_empty() && picker.frozen.is_none() {
                picker.frozen = Some(self.applications.clone());
            }
        }
        self.applications = next.into();
        if matches!(
            self.view,
            View::Applications(_)
                | View::Editor
                | View::Directions
                | View::Instruction(_)
                | View::DirectionTarget(_)
                | View::Binding(..)
                | View::Effective
                | View::Library
                | View::Custom(..)
                | View::Reset(_)
        ) {
            return self.publish(db, false);
        }
        Ok(LayoutEffect::default())
    }

    pub(super) fn describe(&self, binding: &Binding) -> String {
        match binding {
            Binding::SwitchApplication { id } => {
                format!("切换应用 · {}", self.applications.title(id))
            }
            other => views::binding_name(other),
        }
    }

    pub(super) fn pick_application(&mut self, source: PickerSource) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let current = match &source {
            PickerSource::Mapping(source) => {
                Some(source.binding(self, &draft.effective()?.value, draft.fn_layer))
            }
            PickerSource::Instruction(entry) => entry.binding.clone(),
        };
        let anchor = match current {
            Some(Binding::SwitchApplication { id }) => Some(id),
            _ => None,
        };
        self.view = View::Applications(Picker {
            source,
            anchor,
            frozen: None,
        });
        Ok(())
    }

    pub(super) fn application_page(&self, picker: &Picker) -> Model {
        let mut model = Model::page("layout.applications", "选择应用");
        let catalog = picker.frozen.as_ref().unwrap_or(&self.applications);
        let position = picker
            .anchor
            .as_ref()
            .and_then(|id| catalog.positions.get(id))
            .copied();
        let page = position.unwrap_or(0) / PAGE_SIZE;
        let count = catalog.rows.len().div_ceil(PAGE_SIZE);
        if count == 0 {
            model.page.note = "暂无可用应用".into();
        } else if picker.anchor.is_some() && position.is_none() {
            model.page.note = "原应用暂不可用".into();
        } else if count > 1 {
            model.page.note = format!("第 {} / {count} 页", page + 1);
        }
        for (id, title) in catalog.rows.iter().skip(page * PAGE_SIZE).take(PAGE_SIZE) {
            let key = format!("layout.app.{id}");
            if Some(id) == picker.anchor.as_ref() {
                model.page.cursor.clone_from(&key);
            }
            let live = self
                .applications
                .positions
                .get(id)
                .map(|index| &self.applications.rows[*index].1);
            let mut field = Field::new(key, live.unwrap_or(title)).action();
            if let Some(name) = live {
                if self.applications.duplicates.contains(name) {
                    field = field.note(id);
                }
            } else {
                field = field.off(true).note("暂不可用");
            }
            model.add(field, Action::Application(id.clone()));
        }
        if count > 1 {
            for (field, target) in
                Field::page_buttons("layout.apps.prev", "layout.apps.next", page, count)
                    .into_iter()
                    .zip([page.saturating_sub(1), page + 1])
            {
                let anchor = catalog
                    .rows
                    .get(target * PAGE_SIZE)
                    .map(|(id, _)| id.clone());
                model.add(
                    field,
                    Action::Open(View::Applications(Picker {
                        source: picker.source.clone(),
                        anchor,
                        frozen: picker.frozen.clone(),
                    })),
                );
            }
        }
        model
    }

    pub(super) fn apply_application(&mut self, id: String) -> Result<()> {
        let View::Applications(Picker { source, .. }) = &self.view else {
            return Err(LayoutError::Changed);
        };
        if !self.applications.positions.contains_key(&id) {
            return Err(LayoutError::Missing);
        }
        let binding = Binding::SwitchApplication { id };
        let source = match source {
            PickerSource::Mapping(source) => *source,
            PickerSource::Instruction(entry) => {
                self.view = View::Instruction(entry.with_binding(binding));
                return Ok(());
            }
        };
        let before = std::mem::replace(&mut self.view, View::Binding(source, BindingTab::System));
        if let Err(error) = self.change_binding(source, Some(binding)) {
            self.view = before;
            return Err(error);
        }
        Ok(())
    }
}

pub(super) fn restricted_targets(
    model: &mut Model,
    source: BindingSource,
    current: Option<&Binding>,
) {
    let action = SystemAction::ToggleKeyboard;
    let binding = Binding::System { action };
    model.add(
        Field::new(
            "layout.binding.system.ToggleKeyboard",
            views::system_name(action),
        )
        .value(if current == Some(&binding) {
            "selected"
        } else {
            ""
        })
        .action(),
        Action::Binding(source, Some(binding)),
    );
    application_target(model, PickerSource::Mapping(source), current);
}

pub(super) fn application_target(
    model: &mut Model,
    source: PickerSource,
    current: Option<&Binding>,
) {
    let mut field = Field::new("layout.binding.system.SwitchApplication", "切换应用")
        .value(
            if matches!(current, Some(Binding::SwitchApplication { .. })) {
                "selected"
            } else {
                ""
            },
        )
        .action();
    field.inline = true;
    model.add(field, Action::PickApplication(source));
}
