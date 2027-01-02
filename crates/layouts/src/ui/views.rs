use super::*;
use wdeck_input::{SystemAction, TriggerConfig};
use wdeck_protocol::Emphasis;

impl Layouts {
    pub(super) fn publish(&mut self, db: &Connection, live: bool) -> Result<LayoutEffect> {
        let mut model = match &self.view {
            View::Closed => return Ok(LayoutEffect::default()),
            View::Main => self.main_page(db)?,
            View::Sensitivity(_) => self.speed_page(db)?,
            View::Launch => self.launch_page(db)?,
            View::NewLayout => self.creation_page(db)?,
            View::Effective => self.effective_page(db)?,
            View::Library => self.library_page(db)?,
            View::More(id) => self.more_page(db, id)?,
            View::Rename(id) => {
                let mut model = Model::page("layout.name", "重命名预设");
                model.page.style = Style::Dialog;
                model.add(
                    Field::new("layout.name", "预设名称")
                        .value(store::row(db, id)?.name)
                        .edit(64)
                        .keep_edit()
                        .primary(),
                    Action::Rename(id.clone()),
                );
                model
            }
            View::Delete(id) => self.delete_page(db, id)?,
            View::Editor => self.editor_page(db)?,
            View::Applications(picker) => self.application_page(picker),
            View::EditorOptions => self.editor_options()?,
            View::Directions => self.directions_page()?,
            View::Instruction(entry) => self.instruction_page(entry)?,
            View::DirectionTarget(entry) => self.direction_target_page(entry),
            View::Recording(_, steps) => self.recording_page(steps),
            View::Reset(part) => self.reset_page(db, *part)?,
            View::Binding(source, tab) => self.binding_page(*source, *tab)?,
            View::Group(button, tab) => self.button_group_page(*button, *tab)?,
            View::Custom(group, focus) => self.custom_group_page(*group, *focus)?,
            View::ConfirmCustom(group) => self.confirm_custom_page(*group)?,
            View::ConfirmXboxArrows(right) => self.confirm_xbox_arrows(*right),
            View::ConfirmPointerEdit(source, _, binding) => {
                self.confirm_pointer_page(*source, binding.clone())
            }
            View::Stick(right) => self.stick_page(*right)?,
            View::Devices => self.devices_page(),
            View::Test(device) => self.test_page(*device)?,
            View::Calibration(device, axis) => self.calibration_page(*device, *axis)?,
        };
        if matches!(self.view, View::Library) {
            self.selected = None;
        }
        // A direction editor can replace the original sheet underneath a menu.
        // Return to the opener even when both editors share the same page id.
        if self
            .active
            .as_ref()
            .is_some_and(|m| m.page.style == Style::Menu)
        {
            match self.view {
                View::Binding(BindingSource::Button(_), _) => {
                    model.page.cursor = "layout.binding.group".into();
                }
                View::Stick(_) => model.page.cursor = "layout.stick.custom".into(),
                _ => {}
            }
        }
        if matches!(
            self.view,
            View::Launch
                | View::Delete(_)
                | View::Reset(_)
                | View::ConfirmCustom(_)
                | View::ConfirmXboxArrows(_)
                | View::ConfirmPointerEdit(..)
        ) {
            model.add(Field::new("layout.back", "取消").cancel(), Action::Back);
        } else if model.page.style == Style::Menu {
            model.add(Field::new("layout.back", "返回").cancel(), Action::Back);
        } else if matches!(
            self.view,
            View::Library
                | View::Binding(..)
                | View::Stick(_)
                | View::EditorOptions
                | View::Directions
                | View::Instruction(_)
                | View::DirectionTarget(_)
                | View::Recording(..)
                | View::Applications(_)
        ) {
            let label = if matches!(self.view, View::Recording(..) | View::Instruction(_)) {
                "取消"
            } else {
                "返回"
            };
            model.add(
                Field::new("layout.back", label).cancel().show_hint(false),
                Action::Back,
            );
        } else if !matches!(self.view, View::Sensitivity(_)) {
            model.button("layout.back", "返回", Action::Back);
        }
        if !live {
            self.revision = self.revision.saturating_add(1);
        }
        model.page.revision = self.revision;
        self.scope_text_editor(&mut model.page);
        let effect = LayoutEffect {
            page: Some(model.page.clone()),
            ..LayoutEffect::default()
        };
        self.active = Some(model);
        Ok(effect)
    }

    fn scope_text_editor(&mut self, page: &mut Page) {
        // The singleton may switch installations without changing the wire
        // page id or field key. Only consecutive views of the same object
        // share a generation. Nothing parked here is a draft or a permit.
        let previous = self.text_editor.take();
        let target = match (&self.view, &self.draft) {
            (
                View::EditorOptions,
                Some(Draft {
                    target: EditTarget::New(id),
                    ..
                }),
            ) => TextTarget::DraftName(id.clone()),
            (View::Rename(id), _) => TextTarget::Rename(id.clone()),
            (View::Binding(source, _), Some(draft)) => {
                TextTarget::Binding(draft.target.clone(), *source, draft.fn_layer)
            }
            _ => return,
        };
        let Some(field) = page.fields.iter_mut().find(|f| f.keep_edit) else {
            return;
        };
        if self.launching {
            // The first-launch selector is a one-shot service request.
            field.keep_edit = false;
            return;
        }
        let generation = previous
            .filter(|old| old.owner == self.owner && old.target == target)
            .map_or(self.revision, |old| old.generation);
        field.edit_generation = generation;
        self.text_editor = Some(TextEditor {
            owner: self.owner.clone(),
            target,
            generation,
        });
    }

    fn game_choices(
        &self,
        db: &Connection,
        model: &mut Model,
        current: Option<&str>,
    ) -> Result<Option<OutputMode>> {
        let default = store::assigned_id(db, None)?;
        let mut available =
            store::library(db, self.allow_virtual_gamepad, self.native, |info, _| info)?;
        available.sort_by_key(|layout| layout.id != store::XBOX_ID);
        let mut choices = Vec::with_capacity(available.len() + 2);
        if let Some(layout) = available
            .iter()
            .find(|layout| Some(&layout.id) == default.as_ref())
        {
            let label = if self.launching {
                format!("跟随默认 · {}", layout.name)
            } else {
                "跟随默认布局".into()
            };
            choices.push((None, label, layout.mode));
        }
        if !self.launching && self.native {
            let owner = self.owner.as_deref().ok_or(LayoutError::Changed)?;
            if store::xbox::has_game_override(db, owner).unwrap_or(false) {
                choices.push((
                    Some(store::xbox::GAME_XBOX_ID.into()),
                    store::xbox::GAME_XBOX_NAME.into(),
                    OutputMode::MappedXbox,
                ));
            }
        }
        choices.extend(
            available
                .into_iter()
                .map(|layout| (Some(layout.id), layout.name, layout.mode)),
        );
        let index = choices
            .iter()
            .position(|(id, _, _)| id.as_deref() == current);
        let selected = index.map(|i| choices[i].2);
        let (ids, mut names): (Vec<_>, Vec<_>) = choices
            .into_iter()
            .map(|(id, label, _)| (id, label))
            .unzip();
        let index = index.unwrap_or_else(|| {
            // Display the unavailable selection without an action or a
            // synthetic None (which would mean "follow the default").
            names.push("当前配置在此会话不可用".into());
            names.len() - 1
        });
        if self.launching {
            model.add(
                Field::new("layout.pick", "按键预设").choice(names, index),
                Action::Select(ids),
            );
        } else {
            model.add(
                Field::new("layout.assign", "关联布局").choice(names, index),
                Action::Association(ids),
            );
        }
        Ok(selected)
    }

    fn launch_page(&self, db: &Connection) -> Result<Model> {
        let mut m = Model::page("layout.launch", "选择游戏按键布局");
        m.page.style = Style::Dialog;
        let selected = self.game_choices(db, &mut m, self.selected.as_deref())?;
        m.page.note = match selected {
            None => "当前配置在此会话不可用，请重新选择按键预设。",
            Some(OutputMode::MappedXbox) => {
                "仅向已确认的前台游戏发送输入。Home 和侧栏键保留给系统。"
            }
            Some(_) => "记住本次选择。以后可在游戏菜单中更改。",
        }
        .into();
        m.add(
            Field::new("layout.new", "新增预设").child(),
            Action::Open(View::NewLayout),
        );
        m.add(
            Field::new("layout.launch", "保存并启动")
                .confirm(Emphasis::Primary)
                .off(selected.is_none()),
            Action::Launch,
        );
        Ok(m)
    }

    fn creation_page(&self, db: &Connection) -> Result<Model> {
        let mut m = Model::page("layout.create", "新增按键预设");
        m.page.style = Style::Dialog;
        let mut names = Vec::new();
        let mut ids = Vec::new();
        for layout in store::library(db, self.allow_virtual_gamepad, self.native, |info, _| info)? {
            names.push(layout.name);
            ids.push(layout.id);
        }
        let index = ids
            .iter()
            .position(|id| *id == self.base)
            .ok_or(LayoutError::Changed)?;
        m.add(
            Field::new("layout.base", "基于").choice(names, index),
            Action::SelectBase(ids),
        );
        m.add(
            Field::new("layout.name", "输入新名称并编辑")
                .edit(64)
                .primary(),
            Action::NewName,
        );
        Ok(m)
    }

    fn main_page(&self, db: &Connection) -> Result<Model> {
        let owner = self.owner.as_deref().ok_or(LayoutError::Changed)?;
        let mut model = Model::page("layout.main", "游戏按键布局");
        let current = store::assigned_id(db, Some(owner))?;
        let selected = self.game_choices(db, &mut model, current.as_deref())?;
        let Some(effective) = selected.and_then(|_| self.summary(db, Some(owner)).ok()) else {
            model.page.error = "当前配置在此会话不可用，请重新选择关联布局。".into();
            model.add(
                Field::new("layout.library", "预设库").jump(),
                Action::Open(View::Library),
            );
            return Ok(model);
        };
        let xbox = effective.mode == OutputMode::MappedXbox;
        let run = self.xbox_run(owner);
        if effective.mode.private_gamepad() {
            model.page.note = "仅向已核验的前台游戏输出。切回后请松开按键并让摇杆回中。".into();
        }
        model.add(
            Field::new("layout.effective", "游戏内映射")
                .value(effective.name)
                .note(effective.detail)
                .child(),
            Action::Open(View::Effective),
        );
        model.add(
            Field::new("layout.owner_edit", "编辑游戏覆盖").child(),
            Action::Edit(EditTarget::Owner(owner.to_owned())),
        );
        model.add(
            Field::new("layout.temporary_edit", "编辑本次覆盖")
                .child()
                .off(xbox && run.is_none())
                .note(if xbox && run.is_none() {
                    "游戏的独立手柄就绪后可用"
                } else {
                    ""
                }),
            Action::Edit(EditTarget::Temporary(owner.to_owned())),
        );
        let temporary = if xbox {
            run.is_some_and(|run| self.xbox_temporary.contains_key(&run))
        } else {
            self.temporary.contains_key(owner)
        };
        if temporary {
            model.button(
                "layout.temporary_clear",
                "撤销本次覆盖",
                Action::ClearTemporary,
            );
        }
        model.add(
            Field::new("layout.library", "预设库").jump(),
            Action::Open(View::Library),
        );
        model.add(
            Field::new("layout.devices", "按键测试与校准").child(),
            Action::Open(View::Devices),
        );
        Ok(model)
    }

    fn effective_page(&self, db: &Connection) -> Result<Model> {
        let (selection, layout) = self.resolved(db, self.owner.as_deref())?;
        let summary = summary(selection, &layout);
        let mut model = Model::page("layout.effective", summary.name);
        model.page.note = summary.detail;
        if !layout.preset.directions.is_empty() {
            self.note_direction_conflict(&mut model.page, &layout.preset);
        }
        model.page.push(
            Field::new("layout.effective.directions", "方向指令")
                .value(directions::summary(&layout.preset.directions))
                .note(source(&layout, |patch| patch.directions.is_some()))
                .readonly(),
        );
        for button in self.editable_buttons() {
            let origin = if layout.preset.fn_button == Some(button) {
                let origin = source(&layout, |patch| patch.fn_button.is_some());
                match layout.preset.shortcuts.get(&button) {
                    Some(binding) => {
                        format!("{origin} · 占用系统快捷键「{}」", self.describe(binding))
                    }
                    None => origin.into(),
                }
            } else {
                let base = if self
                    .system_keys()
                    .default_action(button, Some((&layout.preset, false)))
                    .is_some()
                {
                    "机身默认"
                } else {
                    source(&layout, |patch| patch.bindings.contains_key(&button))
                };
                let layer = if layout.temporary_patch.overrides_fn(button) {
                    Some("本次覆盖")
                } else if layout.owner_patch.overrides_fn(button) {
                    Some("游戏覆盖")
                } else if layout.preset.preset_fn_keys.contains(&button) {
                    Some("预设覆盖")
                } else {
                    layout
                        .preset
                        .shortcuts
                        .contains_key(&button)
                        .then_some("系统默认")
                };
                let mut origin = with_fn(base, layer);
                if let Some(inherited) = layout.preset.shortcuts.get(&button) {
                    if layout.preset.fn_bindings.get(&button) != Some(inherited) {
                        origin.push_str(&format!(" · 已覆盖「{}」", self.describe(inherited)));
                    }
                }
                if layer.is_some() && layout.preset.fn_button.is_none() {
                    origin.push_str(" · 未分配 Fn");
                }
                origin
            };
            model.page.push(
                Field::new(
                    format!("layout.effective.{button:?}"),
                    self.device_button_name(button),
                )
                .value(button_value(
                    self,
                    self.system_keys(),
                    &layout.preset,
                    button,
                ))
                .note(origin)
                .readonly(),
            );
        }
        for (key, label, value, origin) in [
            (
                "left",
                "左摇杆",
                stick_value_with_fn(&layout.preset, false),
                with_fn(
                    source(&layout, |patch| patch.changes_stick(false, false)),
                    has_fn_stick(&layout.preset, false)
                        .then(|| source(&layout, |patch| patch.changes_stick(false, true))),
                ),
            ),
            (
                "right",
                "右摇杆",
                stick_value_with_fn(&layout.preset, true),
                with_fn(
                    source(&layout, |patch| patch.changes_stick(true, false)),
                    has_fn_stick(&layout.preset, true)
                        .then(|| source(&layout, |patch| patch.changes_stick(true, true))),
                ),
            ),
            (
                "triggers",
                "扳机阈值",
                trigger_value(layout.preset.triggers),
                source(&layout, |patch| patch.triggers.is_some()).into(),
            ),
        ] {
            model.page.push(
                Field::new(format!("layout.effective.{key}"), label)
                    .value(value)
                    .note(origin)
                    .readonly(),
            );
        }
        Ok(model)
    }

    fn devices_page(&self) -> Model {
        let mut model = Model::page("layout.devices", "按键测试与校准");
        for device in self.devices.values() {
            model.add(
                Field::new(
                    format!("layout.device.{}", device.id),
                    clean_name(&device.name),
                )
                .note(format!(
                    "{} 个按键 · {} 个轴",
                    device.buttons.len(),
                    device.axes.len()
                ))
                .child(),
                Action::Observe(device.id),
            );
        }
        if self.devices.is_empty() {
            model.page.note = "当前会话没有已接入的手柄。".into();
        }
        model
    }

    fn test_page(&self, id: u64) -> Result<Model> {
        let device = self.devices.get(&id).ok_or(LayoutError::Missing)?;
        let mut model = Model::page("layout.test", clean_name(&device.name));
        model.page.note =
            "先松开所有按键并让摇杆回中。测试期间拦截普通手柄输入。用触摸、鼠标或键盘返回。".into();
        for &button in device
            .buttons
            .iter()
            .filter(|&&button| button.reserved() || self.has_editable_button(button))
        {
            let state = match self.live.buttons.get(&button) {
                Some(true) => "按下",
                Some(false) => "已松开",
                None => "等待输入",
            };
            let mut field = Field::new(
                format!("layout.test.button.{button:?}"),
                self.device_button_name(button),
            )
            .value(state)
            .readonly();
            let keys = if device.path == "inputplumber:keyboard" {
                self.system_keys()
            } else {
                wdeck_input::SystemKeys::Generic
            };
            if button == Button::QuickAccess && keys.quick_hold() {
                field = field.note("短按仍可用，测试期间不识别长按截图");
            } else if button.reserved() {
                field = field.note("系统快捷键仍可用");
            } else if let Some(preset) = &self.live.preset {
                field = field.note(format!(
                    "布局输出：{}",
                    button_value(self, keys, preset, button)
                ));
            }
            model.page.push(field);
        }
        for &axis in &device.axes {
            let value = self
                .live
                .axes
                .get(&axis)
                .map_or("等待输入".into(), |(raw, normalized)| {
                    format!("{:+.0}% · 原始 {raw}", normalized * 100.0)
                });
            model.add(
                Field::new(format!("layout.test.axis.{axis:?}"), axis_name(axis))
                    .value(value)
                    .note("校准原始范围")
                    .child(),
                Action::Calibration(axis),
            );
        }
        Ok(model)
    }

    fn calibration_page(&self, id: u64, axis: Axis) -> Result<Model> {
        let device = self.devices.get(&id).ok_or(LayoutError::Missing)?;
        let mut model = Model::page("layout.calibration", format!("校准 {}", axis_name(axis)));
        let persistence = if store::stable_path(&device.path) {
            "此设备重新连接后可恢复。".to_owned()
        } else {
            "当前设备没有稳定路径，校准仅本次连接有效。".to_owned()
        };
        model.page.note = if axis.trigger() {
            format!("先松开按键并让摇杆回中。轻按并松开扳机，记录静止位置，再按到底后松开。{persistence}")
        } else {
            format!("先松开按键并让摇杆回中。轻推并松开摇杆，记录中位，再把此轴分别推到两端。{persistence}")
        };
        let reading = self.live.axes.get(&axis).map(|(raw, _)| *raw);
        model.page.push(
            Field::new("layout.cal.raw", "当前原始值")
                .value(reading.map_or("等待输入".into(), |raw| raw.to_string()))
                .readonly(),
        );
        model.add(
            Field::new("layout.cal.neutral", "记录静止位置")
                .action()
                .off(reading.is_none()),
            Action::SampleCenter,
        );
        for (key, label, reading) in [
            ("center", "静止位置", self.sample.center),
            ("minimum", "最小值", self.sample.minimum),
            ("maximum", "最大值", self.sample.maximum),
        ] {
            model.page.push(
                Field::new(format!("layout.cal.{key}"), label)
                    .value(reading.map_or("未采集".into(), |raw| raw.to_string()))
                    .readonly(),
            );
        }
        if !axis.trigger() {
            model.add(
                Field::new("layout.cal.invert", "反转校准方向").toggle(self.sample.invert),
                Action::InvertCalibration,
            );
        }
        model.add(
            Field::new("layout.cal.apply", "应用校准")
                .confirm(Emphasis::Primary)
                .off(self.sample.calibration(axis).is_err()),
            Action::ApplyCalibration,
        );
        Ok(model)
    }
}

pub(super) fn summary(source: LayoutSource, layout: &store::ResolvedLayout) -> LayoutSummary {
    let selection = match source {
        LayoutSource::Installation | LayoutSource::XboxRun(_) => "游戏专用布局",
        LayoutSource::Default => "默认布局",
        LayoutSource::Fallback => "所选布局不可用，已回退",
        LayoutSource::Manual(_) => "侧栏指定",
    };
    let mut detail = format!("{selection} · {}", mode_name(&layout.preset));
    for (scope, patch) in [
        ("游戏覆盖", &layout.owner_patch),
        ("本次覆盖", &layout.temporary_patch),
    ] {
        let count = patch.len();
        if count != 0 {
            detail.push_str(&format!(" · {scope} {count} 项"));
        }
    }
    LayoutSummary {
        source,
        name: layout.name.clone(),
        detail,
        mode: layout.preset.mode,
    }
}

fn source(layout: &store::ResolvedLayout, defines: impl Fn(&LayoutPatch) -> bool) -> &str {
    if defines(&layout.temporary_patch) {
        "本次覆盖"
    } else if defines(&layout.owner_patch) {
        "游戏覆盖"
    } else {
        layout
            .layers
            .iter()
            .find_map(|(name, patch)| defines(patch).then_some(name.as_str()))
            .unwrap_or(layout.builtin)
    }
}

pub(super) fn difference(patched: bool, inherited: impl FnOnce() -> String) -> String {
    if patched {
        format!("已覆盖 · 继承值 {}", inherited())
    } else {
        "继承".into()
    }
}

pub(super) fn mode_name(preset: &Preset) -> &'static str {
    match preset.mode {
        OutputMode::MappedXbox if preset.xbox_identity() => "Xbox 同键输出",
        OutputMode::MappedXbox => "Xbox 自定义映射",
        OutputMode::Gamepad => "手柄输出",
        OutputMode::KeyboardMouse => "键鼠输出",
    }
}

pub(super) fn stick_summary(stick: StickConfig) -> String {
    let mode = stick_name(stick.mode);
    match stick.mode {
        StickMode::Mouse => format!("{mode} · {} px/s", stick.speed),
        StickMode::Scroll => format!("{mode} · {} 格/秒", stick.speed),
        _ => mode.into(),
    }
}

pub(super) fn stick_value(stick: StickConfig) -> String {
    let mut value = stick_summary(stick);
    if stick.mode != StickMode::Disabled {
        value.push_str(&format!(" · 曲线 {}", stick.exponent));
    }
    value
}

fn with_fn(base: impl Into<String>, layer: Option<impl std::fmt::Display>) -> String {
    let base = base.into();
    match layer {
        Some(layer) => format!("{base} · Fn {layer}"),
        None => base,
    }
}

pub(super) fn button_role(
    keys: wdeck_input::SystemKeys,
    preset: &store::LayoutPreset,
    button: Button,
) -> Option<&'static str> {
    if preset.fn_button == Some(button) {
        Some("Fn 修饰键")
    } else if !preset.directions.is_empty()
        && keys.direction_button() == Some(button)
        && !preset.direction_conflict()
    {
        Some("方向指令")
    } else {
        None
    }
}

fn button_value(
    layouts: &Layouts,
    keys: wdeck_input::SystemKeys,
    preset: &store::LayoutPreset,
    button: Button,
) -> String {
    if let Some(label) = button_role(keys, preset, button) {
        label.into()
    } else {
        with_fn(
            keys.default_action(button, Some((preset, false)))
                .map_or_else(
                    || layouts.describe(&preset.binding(button)),
                    |action| system_name(action).into(),
                ),
            preset.fn_bindings.get(&button).map(|b| layouts.describe(b)),
        )
    }
}

pub(super) fn has_fn_stick(preset: &Preset, right: bool) -> bool {
    fn_stick(preset, right).is_some()
        || preset.fn_stick_directions[usize::from(right)].is_some()
        || preset.fn_xbox_sticks[usize::from(right)].is_some()
}

fn stick_value_with_fn(preset: &Preset, right: bool) -> String {
    with_fn(
        groups::stick_layer_value(preset, right, false),
        has_fn_stick(preset, right).then(|| groups::stick_layer_value(preset, right, true)),
    )
}

fn trigger_value(triggers: TriggerConfig) -> String {
    format!(
        "按下 {:.0}% · 释放 {:.0}%",
        100.0 * triggers.press,
        100.0 * triggers.release
    )
}

fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|char| {
            !char.is_control() && !matches!(char, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(100)
        .collect()
}

pub(super) fn button_name(button: Button) -> &'static str {
    match button {
        Button::South => "A",
        Button::East => "B",
        Button::West => "X",
        Button::North => "Y",
        Button::LeftShoulder => "LB",
        Button::RightShoulder => "RB",
        Button::LeftTrigger => "LT",
        Button::RightTrigger => "RT",
        Button::LeftStick => "L3",
        Button::RightStick => "R3",
        Button::Up => "十字键上",
        Button::Down => "十字键下",
        Button::Left => "十字键左",
        Button::Right => "十字键右",
        Button::Start => "菜单",
        Button::Select => "视图",
        Button::BackLeft => "左背键",
        Button::BackRight => "右背键",
        Button::Share => "分享",
        Button::Dots => "三点键",
        Button::Extra => "附加键",
        Button::Home => "Home",
        Button::QuickAccess => "快速访问",
    }
}

fn axis_name(axis: Axis) -> &'static str {
    match axis {
        Axis::LeftX => "左摇杆横轴",
        Axis::LeftY => "左摇杆纵轴",
        Axis::RightX => "右摇杆横轴",
        Axis::RightY => "右摇杆纵轴",
        Axis::LeftTrigger => "左扳机轴",
        Axis::RightTrigger => "右扳机轴",
    }
}

pub(super) fn stick_name(mode: StickMode) -> &'static str {
    match mode {
        StickMode::Disabled => "禁用",
        StickMode::Mouse => "移动鼠标",
        StickMode::Scroll => "滚轮",
        StickMode::Directions => "逐向绑定",
        StickMode::Gamepad => "手柄轴输出",
    }
}

pub(super) fn mouse_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "鼠标左键",
        MouseButton::Middle => "鼠标中键",
        MouseButton::Right => "鼠标右键",
        MouseButton::Back => "鼠标后退键",
        MouseButton::Forward => "鼠标前进键",
    }
}

pub(super) fn binding_name(binding: &Binding) -> String {
    match binding {
        Binding::Disabled => "禁用".into(),
        Binding::Key { key } => format!("{key:?}"),
        Binding::Chord { keys } => keys
            .iter()
            .map(|key| format!("{key:?}"))
            .collect::<Vec<_>>()
            .join("+"),
        Binding::MouseButton { button } => mouse_name(*button).into(),
        Binding::Scroll {
            horizontal,
            vertical,
        } => {
            let directions = [(*horizontal, "左", "右"), (*vertical, "上", "下")]
                .into_iter()
                .filter(|(amount, _, _)| *amount != 0)
                .map(|(amount, negative, positive)| {
                    let direction = if amount < 0 { negative } else { positive };
                    format!("{direction} {}", amount.unsigned_abs())
                })
                .collect::<Vec<_>>();
            format!("滚轮{}", directions.join(" · "))
        }
        Binding::GamepadButton { button } => format!("手柄 {}", button_name(*button)),
        Binding::Pointer => "移动鼠标".into(),
        Binding::System { action } => system_name(*action).into(),
        Binding::SwitchApplication { .. } => "切换应用".into(),
    }
}

pub(super) fn system_name(action: SystemAction) -> &'static str {
    match action {
        SystemAction::VolumeUp => "提高音量",
        SystemAction::VolumeDown => "降低音量",
        SystemAction::Mute => "静音",
        SystemAction::BrightnessUp => "提高亮度",
        SystemAction::BrightnessDown => "降低亮度",
        SystemAction::DoNotDisturb => "免打扰",
        SystemAction::Home => "主页",
        SystemAction::Previous => "上一应用",
        SystemAction::Switcher => "后台",
        SystemAction::Sidebar => "侧栏",
        SystemAction::Screenshot => "截图",
        SystemAction::PowerMenu => "电源菜单",
        SystemAction::ToggleKeyboard => store::TOUCH_KEYBOARD_LABEL,
        SystemAction::RemoteInput => store::REMOTE_INPUT_LABEL,
        SystemAction::SwitchApplication { .. } => "切换应用",
    }
}
