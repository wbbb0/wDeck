//! Edit one instruction privately. Only a complete, valid table enters the layout draft.
use super::*;
use wdeck_input::{DirectionTable, SystemAction};
use wdeck_protocol::{Emphasis, Nav};

const LIMIT: usize = DirectionTable::LIMIT;
const STEPS: std::ops::RangeInclusive<usize> = DirectionTable::STEPS;
const ARROWS: [(Button, &str); 4] = [
    (Button::Left, "←"),
    (Button::Up, "↑"),
    (Button::Down, "↓"),
    (Button::Right, "→"),
];

#[derive(Clone, Debug, Default)]
pub(super) struct Instruction {
    // Local to one revision-checked draft. Never used to merge against a new table.
    slot: Option<usize>,
    sequence: Vec<Button>,
    pub(super) binding: Option<Binding>,
}

impl Instruction {
    pub(super) fn with_binding(&self, binding: Binding) -> Self {
        Self {
            binding: Some(binding),
            ..self.clone()
        }
    }

    fn conflict<'a>(&self, rows: &'a [DirectionBinding]) -> Option<&'a DirectionBinding> {
        if !STEPS.contains(&self.sequence.len()) {
            return None;
        }
        rows.iter().enumerate().find_map(|(slot, row)| {
            (self.slot != Some(slot)
                && (row.sequence.starts_with(&self.sequence)
                    || self.sequence.starts_with(&row.sequence)))
            .then_some(row)
        })
    }
}

#[derive(Clone)]
pub(super) enum DirectionEdit {
    Enable,
    Inherit,
    Step(Button),
    Undo,
    Record,
    Finish,
    Apply,
    Delete,
}

fn arrows(steps: &[Button]) -> String {
    steps
        .iter()
        .filter_map(|step| {
            ARROWS
                .iter()
                .find(|(button, _)| button == step)
                .map(|(_, glyph)| *glyph)
        })
        .collect::<Vec<_>>()
        .join("  ")
}

pub(super) fn summary(rows: &[DirectionBinding]) -> String {
    if rows.is_empty() {
        "已关闭".into()
    } else {
        format!("{} 条", rows.len())
    }
}

impl Draft {
    fn directions(&self) -> &[DirectionBinding] {
        self.patch
            .directions
            .as_deref()
            .unwrap_or(&self.lower.directions)
    }
}

impl Layouts {
    pub fn recording_directions(&self) -> bool {
        self.observed.is_some() && matches!(self.view, View::Recording(..))
    }

    fn direction_pad(&self) -> Option<u64> {
        let mut pads = self
            .devices
            .values()
            .filter(|device| device.path == "inputplumber:xb360");
        let pad = pads.next()?;
        let paired = self
            .devices
            .values()
            .any(|device| device.path == "inputplumber:keyboard");
        let available = [
            Button::South,
            Button::East,
            Button::Up,
            Button::Right,
            Button::Down,
            Button::Left,
        ]
        .iter()
        .all(|button| pad.buttons.contains(button));
        (paired && available && pads.next().is_none()).then_some(pad.id)
    }

    fn instruction_title(&self, binding: &Binding) -> String {
        if let Binding::System { action } = binding {
            if let Some(title) = crate::direction_title(*action) {
                return title.into();
            }
        }
        self.describe(binding)
    }

    pub(super) fn directions_page(&self) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let preset = draft.effective()?;
        let rows = &preset.directions;
        let mut model = Model::page("layout.directions", "方向指令");
        if rows.is_empty() {
            model.page.note = "新增指令后自动启用".into();
        } else if let Some(button) = self.system_keys().direction_button() {
            if preset.direction_conflict() {
                self.note_direction_conflict(&mut model.page, &preset);
            } else {
                model.page.note =
                    format!("按住 {}，依次按下十字键", self.device_button_name(button));
            }
        } else {
            model.page.note = "此机型未分配指令键".into();
        }
        let origin = if draft.patch.directions.is_none() {
            "继承上一级"
        } else {
            match draft.target {
                EditTarget::Temporary(_) => "本次覆盖",
                EditTarget::Owner(_) => "游戏覆盖",
                _ => "预设覆盖",
            }
        };
        model.add(
            Field::new("layout.directions.enabled", "启用方向指令")
                .note(format!("{origin} · {} / {LIMIT} 条", rows.len()))
                .toggle(!rows.is_empty()),
            Action::Direction(DirectionEdit::Enable),
        );
        for (slot, row) in rows.iter().enumerate() {
            let entry = Instruction {
                slot: Some(slot),
                sequence: row.sequence.clone(),
                binding: Some(row.binding.clone()),
            };
            model.add(
                Field::new(
                    format!("layout.directions.{slot}"),
                    self.instruction_title(&row.binding),
                )
                .value(arrows(&row.sequence))
                .child(),
                Action::Open(View::Instruction(entry)),
            );
        }
        if draft.patch.directions.is_some() {
            model.add(
                Field::new("layout.directions.inherit", "恢复继承")
                    .action()
                    .footer(Nav::X, Emphasis::Normal),
                Action::Direction(DirectionEdit::Inherit),
            );
        }
        model.add(
            Field::new("layout.directions.add", "新增指令")
                .child()
                .footer(Nav::Y, Emphasis::Primary)
                .off(rows.len() >= LIMIT),
            Action::Open(View::Instruction(Instruction::default())),
        );
        Ok(model)
    }

    pub(super) fn instruction_page(&self, entry: &Instruction) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let title = if entry.slot.is_some() {
            "编辑指令"
        } else {
            "新增指令"
        };
        let mut model = Model::page("layout.instruction", title);
        let name = entry
            .binding
            .as_ref()
            .map_or_else(|| "选择操作".into(), |b| self.instruction_title(b));
        let conflict = entry.conflict(draft.directions());
        let steps = arrows(&entry.sequence);
        model.page.note = if let Some(other) = conflict {
            let reason = if other.sequence == entry.sequence {
                "重复"
            } else {
                "前缀冲突"
            };
            format!(
                "{reason} · {steps} 与 {}「{}」",
                arrows(&other.sequence),
                self.instruction_title(&other.binding)
            )
        } else if steps.is_empty() {
            format!("依次选择 {}–{} 个方向", STEPS.start(), STEPS.end())
        } else {
            format!(
                "{steps}   ·   {} / {} 步",
                entry.sequence.len(),
                STEPS.end()
            )
        };
        model.add(
            Field::new("layout.instruction.target", "操作")
                .value(name)
                .child(),
            Action::Open(View::DirectionTarget(entry.clone())),
        );
        for (index, (button, glyph)) in ARROWS.into_iter().enumerate() {
            let mut field = Field::new(format!("layout.instruction.{button:?}"), glyph)
                .action()
                .off(entry.sequence.len() >= *STEPS.end());
            field.inline = index > 0;
            model.add(field, Action::Direction(DirectionEdit::Step(button)));
        }
        if self.direction_pad().is_some() {
            model.add(
                Field::new("layout.instruction.record", "用十字键录制").child(),
                Action::Direction(DirectionEdit::Record),
            );
        }
        if entry.slot.is_some() {
            model.add(
                Field::new("layout.instruction.delete", "删除指令")
                    .action()
                    .danger(),
                Action::Direction(DirectionEdit::Delete),
            );
        }
        model.add(
            Field::new("layout.instruction.undo", "撤回一步")
                .action()
                .footer(Nav::X, Emphasis::Normal)
                .off(entry.sequence.is_empty()),
            Action::Direction(DirectionEdit::Undo),
        );
        model.add(
            Field::new("layout.instruction.apply", "完成")
                .confirm(Emphasis::Primary)
                .off(
                    conflict.is_some()
                        || !STEPS.contains(&entry.sequence.len())
                        || entry.binding.is_none(),
                ),
            Action::Direction(DirectionEdit::Apply),
        );
        Ok(model)
    }

    pub(super) fn direction_target_page(&self, entry: &Instruction) -> Model {
        use SystemAction::*;
        let mut model = Model::page("layout.binding", "选择操作");
        let current = entry.binding.as_ref();
        editor::system_targets(
            &mut model,
            current,
            &[
                &[Switcher, Previous, ToggleKeyboard, RemoteInput],
                &[Mute, DoNotDisturb, Home],
            ],
            |action| crate::direction_title(action).unwrap_or_else(|| views::system_name(action)),
            |binding| Action::Open(View::Instruction(entry.with_binding(binding))),
        );
        shortcuts::application_target(
            &mut model,
            shortcuts::PickerSource::Instruction(entry.clone()),
            current,
        );
        model
    }

    pub(super) fn recording_page(&self, steps: &[Button]) -> Model {
        let mut model = Model::page("layout.recording", "录制方向");
        model.page.note = if steps.is_empty() {
            format!("请按十字键，录制 {}–{} 步", STEPS.start(), STEPS.end())
        } else {
            format!(
                "{}   ·   {} / {} 步",
                arrows(steps),
                steps.len(),
                STEPS.end()
            )
        };
        model.add(
            Field::new("layout.recording.finish", "完成录制")
                .action()
                .off(!STEPS.contains(&steps.len())),
            Action::Direction(DirectionEdit::Finish),
        );
        model
    }

    pub(super) fn edit_direction(
        &mut self,
        db: &Connection,
        edit: DirectionEdit,
        value: &str,
    ) -> Result<LayoutEffect> {
        use DirectionEdit::*;
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let mut effect = LayoutEffect::default();
        match (edit, &mut self.view) {
            (Enable, View::Directions) => {
                let enable = value == "true";
                if enable == draft.directions().is_empty() {
                    let paused = if enable {
                        None
                    } else {
                        draft.patch.directions.clone()
                    };
                    let next = if enable {
                        draft.paused_directions.clone().or_else(|| {
                            draft
                                .lower
                                .directions
                                .is_empty()
                                .then(crate::default_directions)
                        })
                    } else {
                        Some(Vec::new())
                    };
                    self.set_directions(next, paused)?;
                }
            }
            (Inherit, View::Directions) => self.set_directions(None, None)?,
            (Step(button), View::Instruction(entry)) if entry.sequence.len() < *STEPS.end() => {
                entry.sequence.push(button);
            }
            (Undo, View::Instruction(entry)) => {
                entry.sequence.pop();
            }
            (Record, View::Instruction(entry)) => {
                let entry = entry.clone();
                self.check_draft(db, draft)?;
                let pad = self.direction_pad().ok_or(LayoutError::Missing)?;
                effect = self.start_observation(db, pad)?;
                self.view = View::Recording(entry, Vec::new());
            }
            (Finish, View::Recording(entry, steps)) if STEPS.contains(&steps.len()) => {
                entry.sequence = std::mem::take(steps);
                self.view = View::Instruction(entry.clone());
                effect = self.retire_observation();
            }
            (change @ (Apply | Delete), View::Instruction(entry)) => {
                let mut rows = draft.directions().to_vec();
                if matches!(change, Delete) {
                    let slot = entry
                        .slot
                        .filter(|i| *i < rows.len())
                        .ok_or(LayoutError::Changed)?;
                    rows.remove(slot);
                } else {
                    let row = DirectionBinding {
                        sequence: entry.sequence.clone(),
                        binding: entry.binding.clone().ok_or(LayoutError::InvalidBinding)?,
                    };
                    if let Some(slot) = entry.slot {
                        *rows.get_mut(slot).ok_or(LayoutError::Changed)? = row;
                    } else {
                        rows.push(row);
                    }
                }
                crate::validate_directions(&rows)?;
                self.set_directions(Some(rows), None)?;
                self.view = View::Directions;
            }
            _ => return Err(LayoutError::Changed),
        }
        Ok(effect)
    }

    fn set_directions(
        &mut self,
        next: Option<Vec<DirectionBinding>>,
        paused: Option<Vec<DirectionBinding>>,
    ) -> Result<()> {
        self.change_patch(|patch, _, _, _| patch.directions = next)?;
        self.draft
            .as_mut()
            .ok_or(LayoutError::Changed)?
            .paused_directions = paused;
        Ok(())
    }

    pub(super) fn record_direction(
        &mut self,
        db: &Connection,
        button: Button,
    ) -> Result<LayoutEffect> {
        let View::Recording(_, steps) = &mut self.view else {
            return Err(LayoutError::Changed);
        };
        match button {
            Button::East => return self.stop_observation(db),
            Button::South if STEPS.contains(&steps.len()) => {
                let mut effect = self.edit_direction(db, DirectionEdit::Finish, "")?;
                effect.page = self.publish(db, false)?.page;
                return Ok(effect);
            }
            Button::Up | Button::Down | Button::Left | Button::Right
                if steps.len() < *STEPS.end() =>
            {
                steps.push(button);
                return self.publish(db, false);
            }
            _ => {}
        }
        Ok(LayoutEffect::default())
    }
}
