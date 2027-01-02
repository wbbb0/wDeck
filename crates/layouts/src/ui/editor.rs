use super::{
    groups::{stick_layer_value, stick_title, ButtonGroup},
    views::{button_name, difference, system_name},
    *,
};
use crate::speed::Speed;
use wdeck_input::SystemAction;
use wdeck_protocol::{DeviceMap, Emphasis, MapItem, Nav};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BindingTab {
    Mouse,
    MainKeys,
    FunctionKeys,
    System,
    Gamepad,
}

impl BindingTab {
    const KEYBOARD_MOUSE: [Self; 4] = [
        Self::Mouse,
        Self::MainKeys,
        Self::FunctionKeys,
        Self::System,
    ];

    const XBOX: [Self; 5] = [
        Self::Gamepad,
        Self::Mouse,
        Self::MainKeys,
        Self::FunctionKeys,
        Self::System,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Mouse => "mouse",
            Self::MainKeys => "main",
            Self::FunctionKeys => "function",
            Self::System => "system",
            Self::Gamepad => "gamepad",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Mouse => "鼠标",
            Self::MainKeys => "键盘主区",
            Self::FunctionKeys => "键盘功能区",
            Self::System => "系统功能",
            Self::Gamepad => "手柄",
        }
    }
}

impl Layouts {
    pub(super) fn note_direction_conflict(&self, page: &mut Page, preset: &Preset) {
        let Some(button) = self.system_keys().direction_button() else {
            return;
        };
        if !preset.direction_conflict() {
            return;
        }
        let source = match preset.fn_button {
            Some(Button::Up | Button::Right | Button::Down | Button::Left) => {
                "方向键用作 Fn".into()
            }
            Some(source) if source == button => {
                format!("{} 用作 Fn", self.device_button_name(button))
            }
            _ => {
                let mut assignments = Vec::new();
                for (layer, bindings) in
                    [("基础层", &preset.bindings), ("Fn 层", &preset.fn_bindings)]
                {
                    if let Some(binding) = bindings.get(&button) {
                        assignments.push(format!("{layer}「{}」", self.describe(binding)));
                    }
                }
                format!(
                    "{} 已被{}占用",
                    self.device_button_name(button),
                    assignments.join("、")
                )
            }
        };
        if !page.note.is_empty() && !page.note.ends_with('。') {
            page.note.push_str(" · ");
        }
        page.note.push_str(&format!("{source}，方向指令不可用"));
    }

    pub(super) fn editor_page(&self, db: &Connection) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let stale = self.check_draft(db, draft).is_err();
        let mut preset = draft.effective()?;
        if !stale {
            if let Some(speed) = self.editor_speed(db, draft)? {
                speed.apply(&mut preset.value);
            }
        }
        let mut model = Model::page("layout.editor", draft.title.clone());
        if !preset.directions.is_empty() {
            self.note_direction_conflict(&mut model.page, &preset);
        }
        if stale {
            model.page.title = "布局或运行实例已变化 · 草稿已保留".into();
        }
        model.add(
            Field::new("layout.save", "保存布局")
                .confirm(Emphasis::Primary)
                .off(stale),
            Action::Save,
        );
        model.button("layout.layer", "切换编辑层", Action::ChangeLayer);
        model.add(
            Field::new("layout.options", "布局选项").child(),
            Action::Open(View::EditorOptions),
        );

        let mut items = Vec::new();
        let binding_tab = if preset.mode == OutputMode::KeyboardMouse {
            BindingTab::MainKeys
        } else {
            BindingTab::Gamepad
        };
        for part in self.map_parts(&preset, draft.fn_layer) {
            let modifier = part.is_fn_source(&preset);
            let key = part.key();
            let (label, view) = match part {
                MapPart::Button(button) => (
                    self.device_button_name(button),
                    if modifier {
                        View::EditorOptions
                    } else {
                        View::Binding(BindingSource::Button(button), binding_tab)
                    },
                ),
                MapPart::Stick(right) => {
                    (if right { "右摇杆" } else { "左摇杆" }, View::Stick(right))
                }
            };
            let mut reset = String::new();
            let overridden = !modifier && part.overridden(draft, &preset);
            if overridden {
                reset = match part {
                    MapPart::Button(button) => format!("layout.reset.{button:?}"),
                    MapPart::Stick(false) => "layout.reset.left".into(),
                    MapPart::Stick(true) => "layout.reset.right".into(),
                };
                model.button(&reset, "恢复默认", Action::Open(View::Reset(part)));
            }
            let note = if modifier {
                "更改或取消 Fn 修饰键".into()
            } else {
                let inherited = part.inherited(draft, &preset)?;
                difference(overridden, || part.map_value(self, &inherited, false))
            };
            model.add(
                Field::new(&key, label)
                    .value(part.map_value(self, &preset, draft.fn_layer))
                    .note(note)
                    .child(),
                Action::Open(view),
            );
            items.push(MapItem {
                key,
                reset,
                other: part.map_value(self, &preset, !draft.fn_layer),
                inherited: !modifier && !part.has_fn_override(&preset),
            });
        }
        if items.is_empty() {
            model.page.note = "当前手柄没有可编辑的按键或摇杆".into();
            return Ok(model);
        }
        model.page.device_map = Some(DeviceMap {
            device: self.device,
            fn_layer: draft.fn_layer,
            items,
        });
        Ok(model)
    }

    pub(super) fn editor_options(&self) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let preset = draft.effective()?;
        let mut model = Model::page("layout.options", "布局选项");
        match &draft.target {
            EditTarget::New(_) => model.add(
                Field::new("layout.name", "预设名称")
                    .value(&draft.title)
                    .edit(64)
                    .keep_edit(),
                Action::DraftName,
            ),
            EditTarget::Named(id) if preset.mode.game_mappings() => model.add(
                Field::new("layout.speed", "摇杆鼠标灵敏度").child(),
                Action::Open(View::Sensitivity(id.clone())),
            ),
            _ => {}
        }
        if let Some(button) = preset.fn_button {
            if let Some(binding) = preset.shortcuts.get(&button) {
                model.page.note = format!(
                    "{} 用作 Fn，系统快捷键「{}」在此布局中不可用",
                    self.device_button_name(button),
                    self.describe(binding)
                );
            }
        }
        if !preset.directions.is_empty() {
            self.note_direction_conflict(&mut model.page, &preset);
        }
        let current_source = preset.fn_button.filter(|&button| {
            !preset.inherits_builtin_fn_source || self.has_editable_button(button)
        });
        let source_label = |source: &Option<Button>| match source {
            Some(button) if self.has_editable_button(*button) => {
                self.device_button_name(*button).into()
            }
            Some(button) => format!("{}（此机型不可用）", button_name(*button)),
            None => "未分配".into(),
        };
        if preset.mode.game_mappings() {
            if self
                .active
                .as_ref()
                .is_none_or(|active| active.page.id != model.page.id)
            {
                model.page.cursor = "layout.fn.source".into();
            }
            let mut sources = vec![None];
            sources.extend(self.editable_buttons().map(Some));
            if !sources.contains(&current_source) {
                sources.push(current_source);
            }
            let index = sources
                .iter()
                .position(|source| *source == current_source)
                .unwrap_or(0);
            let labels = sources.iter().map(source_label);
            let mut choices: Vec<_> = sources.iter().copied().map(Some).collect();
            let inherit = draft.patch.fn_button.is_some();
            if inherit {
                choices.push(None);
            }
            model.add(
                Field::new("layout.fn.source", "Fn 修饰键")
                    .note("按住时使用 Fn 层。")
                    .choice(labels.chain(inherit.then(|| "继承上一级".into())), index),
                Action::FnSource(choices),
            );
        } else {
            model.page.push(
                Field::new("layout.fn.source", "Fn 修饰键")
                    .value(source_label(&current_source))
                    .readonly(),
            );
        }
        model.add(
            Field::new("layout.directions", "方向指令")
                .value(directions::summary(&preset.directions))
                .note(if draft.patch.directions.is_some() {
                    "自定义"
                } else {
                    "继承上一级"
                })
                .child(),
            Action::Open(View::Directions),
        );
        if !self.has_editable_button(Button::LeftTrigger)
            && !self.has_editable_button(Button::RightTrigger)
        {
            return Ok(model);
        }
        let position = |level: f32| (level * 100.0).round() as i32;
        for (key, title, value, lower, minimum, maximum, press) in [
            (
                "layout.trigger.press",
                "扳机按下阈值 %",
                preset.triggers.press,
                draft.lower.triggers.press,
                position(preset.triggers.release) + 1,
                100,
                true,
            ),
            (
                "layout.trigger.release",
                "扳机释放阈值 %",
                preset.triggers.release,
                draft.lower.triggers.release,
                0,
                position(preset.triggers.press) - 1,
                false,
            ),
        ] {
            model.add(
                Field::new(key, title)
                    .note(difference(draft.patch.triggers.is_some(), || {
                        format!("{}%", position(lower))
                    }))
                    .range(minimum, maximum, 1, position(value)),
                Action::TriggerValue(press),
            );
        }
        if draft.patch.triggers.is_some() {
            model.button(
                "layout.trigger.inherit",
                "继承扳机阈值",
                Action::TriggerReset,
            );
        }
        Ok(model)
    }

    pub(super) fn reset_page(&self, db: &Connection, part: MapPart) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let mut current = draft.effective()?;
        if !part.overridden(draft, &current) {
            return Err(LayoutError::Changed);
        }
        let mut restored = part.restored(draft)?;
        if let Some(speed) = self.editor_speed(db, draft)? {
            speed.apply(&mut current.value);
            speed.apply(&mut restored.value);
        }
        let label = match part {
            MapPart::Button(button) => self.device_button_name(button),
            MapPart::Stick(false) => "左摇杆",
            MapPart::Stick(true) => "右摇杆",
        };
        let mut model = Model::page(
            "layout.reset",
            format!("恢复 {label} · {}", layer_name(draft.fn_layer)),
        );
        model.page.style = Style::Confirm;
        model.page.cursor = "layout.back".into();
        let target = if draft.fn_layer
            && matches!(part, MapPart::Button(key) if draft.patch.overrides_fn(key))
        {
            "跟随上一级"
        } else if draft.fn_layer {
            "继承基础层"
        } else {
            "默认"
        };
        let (old_value, restored_value) = match part {
            MapPart::Button(_) => (
                part.map_value(self, &current, draft.fn_layer),
                part.map_value(self, &restored, draft.fn_layer),
            ),
            MapPart::Stick(right) => {
                let index = usize::from(right);
                let old = current.stick_for_layer(index, draft.fn_layer);
                let new = restored.stick_for_layer(index, draft.fn_layer);
                let direction_changed = (old.mode == StickMode::Directions
                    || new.mode == StickMode::Directions)
                    && current.directions_for_layer(index, draft.fn_layer)
                        != restored.directions_for_layer(index, draft.fn_layer);
                (
                    changed_stick_value(
                        &current,
                        right,
                        draft.fn_layer,
                        old,
                        new,
                        direction_changed,
                    ),
                    changed_stick_value(
                        &restored,
                        right,
                        draft.fn_layer,
                        old,
                        new,
                        direction_changed,
                    ),
                )
            }
        };
        model.page.note = format!("当前：{old_value}\n{target}：{restored_value}");
        if let (MapPart::Stick(right), OutputMode::MappedXbox) = (part, current.mode) {
            let other = StickSide::from_right(!right);
            for layer in [false, true]
                .into_iter()
                .filter(|layer| *layer || !draft.fn_layer)
            {
                if current.xbox_stick_for_layer(other, layer).target
                    != restored.xbox_stick_for_layer(other, layer).target
                {
                    let value = groups::stick_layer_value(&restored, !right, layer);
                    model.page.note.push_str(&format!(
                        "\n{} · {} 同时调整为 {value}",
                        groups::stick_title(!right),
                        layer_name(layer),
                    ));
                }
            }
        }
        model.add(
            Field::new("layout.reset.confirm", "恢复").confirm(Emphasis::Primary),
            Action::ConfirmReset(part),
        );
        Ok(model)
    }

    pub(super) fn binding_page(&self, source: BindingSource, tab: BindingTab) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let preset = draft.effective()?;
        let current = source.binding(self, &preset, draft.fn_layer);
        let role = source
            .button()
            .and_then(|button| views::button_role(self.system_keys(), &preset, button));
        let selected = role.is_none().then_some(&current);
        let mut model = Model::page("layout.binding", format!("{}的绑定", source.title(self)));
        model.page.note = format!(
            "{} · 当前：{}",
            layer_name(draft.fn_layer),
            role.map_or_else(|| self.describe(&current), str::to_owned),
        );
        let inherited = if let Some(button) = source.button() {
            let part = MapPart::Button(button);
            let base = part.inherited(draft, &preset)?;
            part.map_value(self, &base, false)
        } else {
            let base = if draft.fn_layer {
                &preset
            } else {
                &draft.lower
            };
            self.describe(&source.binding(self, base, false))
        };
        model.button(
            "layout.binding.inherit",
            if draft.fn_layer {
                "沿用基础层".to_owned()
            } else {
                format!("继承 {inherited}")
            },
            Action::Binding(source, None),
        );
        add_target(
            &mut model,
            source,
            selected,
            "layout.binding.disable",
            "显式禁用",
            Binding::Disabled,
            true,
        );
        if let Some(button) = source.button().filter(|_| draft.fn_layer) {
            let source = if draft.patch.overrides_fn(button) {
                let mut inherit = Field::new("layout.binding.follow", "跟随上一级").action();
                inherit.inline = true;
                model.add(inherit, Action::Follow(button));
                match draft.target {
                    EditTarget::Temporary(_) => "本次覆盖",
                    EditTarget::Owner(_) => "游戏覆盖",
                    _ => "预设覆盖",
                }
            } else if draft.lower.owner_fn_keys.contains(&button) {
                "游戏覆盖"
            } else if draft.lower.preset_fn_keys.contains(&button) {
                "预设覆盖"
            } else if draft.lower.shortcuts.contains_key(&button) {
                "系统默认"
            } else {
                "沿用基础层"
            };
            model.page.note.push_str(&format!(" · {source}"));
            if matches!(current, Binding::SwitchApplication { .. })
                && matches!(
                    draft.target,
                    EditTarget::Owner(_) | EditTarget::Temporary(_)
                )
            {
                model.page.note.push_str(" · 返回键跟随目标布局");
            }
            if let Some(binding) = draft
                .lower
                .shortcuts
                .get(&button)
                .filter(|b| Some(*b) != preset.fn_bindings.get(&button))
            {
                model
                    .page
                    .note
                    .push_str(&format!(" · 已覆盖「{}」", self.describe(binding)));
            }
        }
        if preset.mode == OutputMode::Gamepad && draft.fn_layer {
            shortcuts::restricted_targets(&mut model, source, selected);
            return Ok(model);
        }
        let mapped = draft.lower.mode == OutputMode::MappedXbox;
        if draft.lower.mode.game_mappings() {
            let value = match &current {
                Binding::Key { key } => format!("{key:?}"),
                Binding::Chord { keys } => keys
                    .iter()
                    .map(|key| format!("{key:?}"))
                    .collect::<Vec<_>>()
                    .join("+"),
                _ => String::new(),
            };
            let mut combo = Field::new("layout.binding.keys", "按键或组合键")
                .note("例如 Enter、Ctrl+Shift+S")
                .value(value)
                .edit(100)
                .keep_edit();
            combo.inline = true;
            model.add(combo, Action::Keys(source));
            if let BindingSource::Button(button) = source {
                if let Some(group) = ButtonGroup::of(button) {
                    let mut field =
                        Field::new("layout.binding.group", format!("{}整组设置", group.title()))
                            .menu();
                    field.inline = true;
                    model.add(field, Action::Open(View::Group(button, tab)));
                }
            }
            let tabs: &[BindingTab] = if mapped {
                &BindingTab::XBOX
            } else {
                &BindingTab::KEYBOARD_MOUSE
            };
            let index = tabs
                .iter()
                .position(|&candidate| candidate == tab)
                .ok_or(LayoutError::Changed)?;
            for (index, target) in tabs.iter().copied().enumerate() {
                let mut field = Field::new(
                    format!("layout.binding.tab.{}", target.key()),
                    target.title(),
                )
                .value(if target == tab { "selected" } else { "" })
                .action();
                field.inline = index > 0;
                model.add(field, Action::Open(View::Binding(source, target)));
            }
            for (key, nav, offset) in [
                ("layout.binding.prev", Nav::Lb, tabs.len() - 1),
                ("layout.binding.next", Nav::Rb, 1),
            ] {
                let next = tabs[(index + offset) % tabs.len()];
                model.add(
                    Field::new(key, next.title())
                        .action()
                        .footer(nav, Emphasis::Normal),
                    Action::Open(View::Binding(source, next)),
                );
            }
        }
        add_binding_targets(&mut model, source, selected, tab, mapped);
        if tab == BindingTab::System {
            shortcuts::application_target(
                &mut model,
                shortcuts::PickerSource::Mapping(source),
                selected,
            );
        }
        Ok(model)
    }

    pub(super) fn stick_page(&self, right: bool) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.effective()?;
        let stick = effective.stick_for_layer(usize::from(right), draft.fn_layer);
        let mut model = Model::page("layout.stick", stick_title(right));
        model.page.note = layer_name(draft.fn_layer).into();
        use StickOutput::{Arrows, Custom, Mode};
        let mut modes = if draft.lower.mode == OutputMode::Gamepad {
            vec![Mode(StickMode::Disabled), Mode(StickMode::Gamepad)]
        } else {
            vec![
                Mode(StickMode::Disabled),
                Mode(StickMode::Mouse),
                Mode(StickMode::Scroll),
                Arrows,
                Custom,
            ]
        };
        let xbox = draft.lower.mode == OutputMode::MappedXbox;
        if xbox {
            modes.insert(0, Mode(StickMode::Gamepad));
        }
        let selected = StickOutput::current(&effective, right, draft.fn_layer);
        let index = modes
            .iter()
            .position(|&mode| mode == selected)
            .ok_or(LayoutError::InvalidBinding)?;
        model.add(
            Field::new("layout.stick.mode", "摇杆输出")
                .choice(modes.iter().map(|mode| mode.title()), index),
            Action::StickMode(right, modes),
        );
        if draft.lower.mode.game_mappings() {
            model.add(
                Field::new(
                    "layout.stick.custom",
                    if selected == Custom {
                        "编辑四个方向"
                    } else {
                        "自定义方向"
                    },
                )
                .child(),
                Action::Custom(GroupSource::Stick(right)),
            );
        }
        let policy = effective.xbox_stick_for_layer(StickSide::from_right(right), draft.fn_layer);
        let xbox_axis = xbox && stick.mode == StickMode::Gamepad;
        if xbox_axis {
            let other = effective.stick_for_layer(usize::from(!right), draft.fn_layer);
            let occupied = effective
                .xbox_stick_for_layer(StickSide::from_right(!right), draft.fn_layer)
                .target;
            let labels = [false, true].map(|is_right| {
                let name = stick_title(is_right);
                if other.mode == StickMode::Gamepad && StickSide::from_right(is_right) == occupied {
                    format!("{name}（交换两根摇杆）")
                } else {
                    name.into()
                }
            });
            model.add(
                Field::new("layout.stick.xbox-target", "Xbox 摇杆目标")
                    .choice(labels, policy.target.index()),
                Action::XboxStickTarget(right),
            );
            model.add(
                Field::new("layout.stick.xbox-adjusted", "使用轴参数").toggle(policy.adjusted),
                Action::XboxStickAdjusted(right),
            );
        }
        if !xbox_axis || policy.adjusted {
            model.add(
                Field::new("layout.stick.deadzone", "死区 %").range(
                    0,
                    80,
                    1,
                    (stick.deadzone * 100.0).round() as i32,
                ),
                Action::StickValue(right, "deadzone"),
            );
            model.add(
                Field::new("layout.stick.hysteresis", "滞回 %").range(
                    0,
                    20,
                    1,
                    (stick.hysteresis * 100.0).round() as i32,
                ),
                Action::StickValue(right, "hysteresis"),
            );
            if stick.mode == StickMode::Scroll {
                model.add(
                    Field::new("layout.stick.speed", "滚轮速度").range(
                        1,
                        60,
                        1,
                        stick.speed.round() as i32,
                    ),
                    Action::StickValue(right, "speed"),
                );
            }
            if stick.mode != StickMode::Directions {
                model.add(
                    Field::new("layout.stick.exponent", "曲线指数 × 100").range(
                        25,
                        500,
                        1,
                        (stick.exponent * 100.0).round() as i32,
                    ),
                    Action::StickValue(right, "exponent"),
                );
            }
            model.add(
                Field::new("layout.stick.invert", "反转纵轴").toggle(stick.invert_y),
                Action::StickValue(right, "invert"),
            );
        }
        let inherited = stick_layer_value(
            if draft.fn_layer {
                &effective
            } else {
                &draft.lower
            },
            right,
            false,
        );
        model.button(
            "layout.stick.inherit",
            format!("继承 {inherited}"),
            Action::StickReset(right),
        );
        Ok(model)
    }

    fn editor_speed(&self, db: &Connection, draft: &Draft) -> Result<Option<Speed>> {
        match &draft.target {
            EditTarget::New(id) | EditTarget::Named(id) => Speed::resolve(db, id).map(Some),
            EditTarget::Owner(owner) | EditTarget::Temporary(owner)
                if draft.lower.mode == OutputMode::MappedXbox =>
            {
                Ok(store::xbox::configured(db, owner)?.speed)
            }
            EditTarget::Owner(_) | EditTarget::Temporary(_) => {
                Ok(
                    store::configured(db, self.owner.as_deref(), self.allow_virtual_gamepad)?
                        .1
                        .speed,
                )
            }
        }
    }

    pub(super) fn map_parts(
        &self,
        preset: &Preset,
        layer: bool,
    ) -> impl Iterator<Item = MapPart> + '_ {
        let restricted = preset.mode == OutputMode::Gamepad && layer;
        self.editable_buttons()
            .filter(move |button| !restricted || button.shortcut_key())
            .map(MapPart::Button)
            .chain(
                [false, true]
                    .into_iter()
                    .filter(move |&right| !restricted && self.has_stick(right))
                    .map(MapPart::Stick),
            )
    }

    pub(super) fn editable_buttons(&self) -> impl Iterator<Item = Button> + '_ {
        Button::ALL
            .iter()
            .copied()
            .filter(|&button| self.has_editable_button(button))
    }

    // A generic layout can be prepared offline. While connected, combine
    // reported controls across nodes so a split controller remains usable.
    fn generic_connected(&self) -> bool {
        self.device == DeviceKind::Generic && !self.devices.is_empty()
    }

    fn has_stick(&self, right: bool) -> bool {
        let axes = if right {
            [Axis::RightX, Axis::RightY]
        } else {
            [Axis::LeftX, Axis::LeftY]
        };
        !self.generic_connected()
            || self
                .devices
                .values()
                .any(|d| d.axes.iter().any(|axis| axes.contains(axis)))
    }

    pub(super) fn has_editable_button(&self, button: Button) -> bool {
        if self.generic_connected() && !self.devices.values().any(|d| d.buttons.contains(&button)) {
            return false;
        }
        match button {
            Button::BackLeft | Button::BackRight => self.device != DeviceKind::Generic,
            Button::Share | Button::Dots | Button::Extra => self.device == DeviceKind::PocketDs,
            _ => !button.reserved(),
        }
    }

    pub(super) fn device_button_name(&self, button: Button) -> &'static str {
        match (self.device, button) {
            (DeviceKind::PocketDs, Button::BackLeft) => "LC",
            (DeviceKind::PocketDs, Button::BackRight) => "RC",
            (DeviceKind::Ally, Button::BackLeft) => "M2",
            (DeviceKind::Ally, Button::BackRight) => "M1",
            _ => button_name(button),
        }
    }
}

fn changed_stick_value(
    preset: &Preset,
    right: bool,
    fn_layer: bool,
    old: StickConfig,
    new: StickConfig,
    directions_changed: bool,
) -> String {
    let stick = preset.stick_for_layer(usize::from(right), fn_layer);
    let mut values = Vec::new();
    if directions_changed
        || old.mode != new.mode
        || old.speed != new.speed
        || old.exponent != new.exponent
        || old == new
    {
        values.push(stick_layer_value(preset, right, fn_layer));
    }
    if old.deadzone != new.deadzone {
        values.push(format!("死区 {:.0}%", stick.deadzone * 100.0));
    }
    if old.hysteresis != new.hysteresis {
        values.push(format!("滞回 {:.0}%", stick.hysteresis * 100.0));
    }
    if old.invert_y != new.invert_y {
        values.push(
            if stick.invert_y {
                "反转纵轴"
            } else {
                "正常纵轴"
            }
            .into(),
        );
    }
    values.join(" · ")
}

impl MapPart {
    fn restored(self, draft: &Draft) -> Result<store::LayoutPreset> {
        let mut patch = draft.patch.clone();
        self.reset(&mut patch, &draft.lower, draft.fn_layer);
        draft.lower.clone().apply(&patch)
    }

    fn inherited<'a>(
        self,
        draft: &'a Draft,
        current: &'a store::LayoutPreset,
    ) -> Result<std::borrow::Cow<'a, store::LayoutPreset>> {
        use std::borrow::Cow;
        if draft.fn_layer {
            Ok(Cow::Borrowed(current))
        } else if self.is_fn_source(&draft.lower) {
            // The parent may consume this key as Fn. Reset only this binding
            // and retain the child's modifier, just like reset confirmation.
            Ok(Cow::Owned(self.restored(draft)?))
        } else {
            Ok(Cow::Borrowed(&draft.lower))
        }
    }

    pub(super) fn key(self) -> String {
        match self {
            Self::Button(button) => format!("layout.button.{button:?}"),
            Self::Stick(false) => "layout.stick.left".into(),
            Self::Stick(true) => "layout.stick.right".into(),
        }
    }

    pub(super) fn is_fn_source(self, preset: &Preset) -> bool {
        matches!(self, Self::Button(button) if preset.fn_button == Some(button))
    }

    pub(super) fn map_value(
        self,
        layouts: &Layouts,
        preset: &store::LayoutPreset,
        fn_layer: bool,
    ) -> String {
        if let Self::Button(button) = self {
            if let Some(label) = views::button_role(layouts.system_keys(), preset, button) {
                return label.into();
            }
        }
        self.value(layouts, preset, fn_layer)
    }

    fn value(self, layouts: &Layouts, preset: &Preset, fn_layer: bool) -> String {
        match self {
            Self::Button(button) => {
                layouts.describe(&layouts.button_binding(preset, button, fn_layer))
            }
            Self::Stick(right) => stick_layer_value(preset, right, fn_layer),
        }
    }

    pub(super) fn has_fn_override(self, preset: &Preset) -> bool {
        match self {
            Self::Button(button) => preset.fn_bindings.contains_key(&button),
            Self::Stick(right) => views::has_fn_stick(preset, right),
        }
    }
}

fn add_target(
    model: &mut Model,
    source: BindingSource,
    current: Option<&Binding>,
    key: impl Into<String>,
    title: impl Into<String>,
    binding: Binding,
    inline: bool,
) {
    let mut field = Field::new(key, title)
        .value(if current == Some(&binding) {
            "selected"
        } else {
            ""
        })
        .action();
    field.inline = inline;
    model.add(field, Action::Binding(source, Some(binding)));
}

fn add_binding_targets(
    model: &mut Model,
    source: BindingSource,
    current: Option<&Binding>,
    tab: BindingTab,
    mapped: bool,
) {
    match tab {
        BindingTab::MainKeys | BindingTab::FunctionKeys => {
            let rows = if tab == BindingTab::MainKeys {
                MAIN_KEYS
            } else {
                FUNCTION_KEYS
            };
            for row in rows {
                for (index, &key) in row.iter().enumerate() {
                    add_target(
                        model,
                        source,
                        current,
                        format!("layout.binding.key.{key:?}"),
                        keyboard_target_name(key),
                        Binding::Key { key },
                        index > 0,
                    );
                }
            }
        }
        BindingTab::Mouse => {
            let mouse = |button, title| {
                (
                    format!("layout.binding.mouse.{button:?}"),
                    title,
                    Binding::MouseButton { button },
                )
            };
            let scroll = |key, title, horizontal, vertical| {
                (
                    format!("layout.binding.scroll.{key}"),
                    title,
                    Binding::Scroll {
                        horizontal,
                        vertical,
                    },
                )
            };
            let front = [
                mouse(MouseButton::Left, "左键"),
                mouse(MouseButton::Middle, "中键"),
                mouse(MouseButton::Right, "右键"),
                scroll("up", "滚轮上", 0, -1),
            ];
            let middle = [
                mouse(MouseButton::Forward, "前进侧键"),
                scroll("left", "滚轮左", -1, 0),
                scroll("right", "滚轮右", 1, 0),
            ];
            let back = [
                mouse(MouseButton::Back, "后退侧键"),
                scroll("down", "滚轮下", 0, 1),
            ];
            for row in [front.as_slice(), middle.as_slice(), back.as_slice()] {
                for (index, (key, title, binding)) in row.iter().enumerate() {
                    add_target(
                        model,
                        source,
                        current,
                        key,
                        *title,
                        binding.clone(),
                        index > 0,
                    );
                }
            }
        }
        BindingTab::Gamepad => {
            for row in GAMEPAD_TARGETS {
                for (index, &output) in row
                    .iter()
                    .filter(|button| {
                        if mapped {
                            button.xbox_target().is_some()
                        } else {
                            button.virtual_target()
                        }
                    })
                    .enumerate()
                {
                    add_target(
                        model,
                        source,
                        current,
                        format!("layout.binding.pad.{output:?}"),
                        button_name(output),
                        Binding::GamepadButton { button: output },
                        index > 0,
                    );
                }
            }
        }
        BindingTab::System => {
            system_targets(model, current, SYSTEM_TARGETS, system_name, |binding| {
                Action::Binding(source, Some(binding))
            })
        }
    }
}

pub(super) fn system_targets(
    model: &mut Model,
    current: Option<&Binding>,
    rows: &[&[SystemAction]],
    title: impl Fn(SystemAction) -> &'static str,
    select: impl Fn(Binding) -> Action,
) {
    for row in rows {
        for (index, &action) in row.iter().enumerate() {
            let binding = Binding::System { action };
            let mut field = Field::new(format!("layout.binding.system.{action:?}"), title(action))
                .value(if current == Some(&binding) {
                    "selected"
                } else {
                    ""
                })
                .action();
            field.inline = index > 0;
            model.add(field, select(binding));
        }
    }
}

const MAIN_KEYS: &[&[Key]] = {
    use Key::*;
    &[
        &[
            Grave, Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8, Num9, Num0, Minus, Equal,
            Backspace,
        ],
        &[
            Tab,
            Q,
            W,
            E,
            R,
            T,
            Y,
            U,
            I,
            O,
            P,
            LeftBracket,
            RightBracket,
            Backslash,
        ],
        &[A, S, D, F, G, H, J, K, L, Semicolon, Apostrophe, Enter],
        &[Shift, Z, X, C, V, B, N, M, Comma, Period, Slash, RightShift],
        &[Control, Super, Alt, Space, RightAlt, RightControl],
    ]
};
const FUNCTION_KEYS: &[&[Key]] = {
    use Key::*;
    &[
        &[Escape, F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12],
        &[Insert, Home, PageUp, Up],
        &[Delete, End, PageDown, Menu, Left, Down, Right],
    ]
};
const GAMEPAD_TARGETS: &[&[Button]] = {
    use Button::*;
    &[
        &[LeftTrigger, LeftShoulder, RightShoulder, RightTrigger],
        &[Up, North],
        &[Left, Down, Right, West, South, East],
        &[LeftStick, Select, Start, RightStick],
        &[BackLeft, BackRight],
    ]
};
const SYSTEM_TARGETS: &[&[SystemAction]] = {
    use SystemAction::*;
    &[
        &[VolumeUp, VolumeDown, Mute],
        &[BrightnessUp, BrightnessDown, DoNotDisturb],
        &[Home, Previous, Switcher, Sidebar, PowerMenu],
        &[ToggleKeyboard, RemoteInput, Screenshot],
    ]
};

fn keyboard_target_name(key: Key) -> String {
    match key {
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::Grave => "`",
        Key::Minus => "-",
        Key::Equal => "=",
        Key::LeftBracket => "[",
        Key::RightBracket => "]",
        Key::Backslash => "\\",
        Key::Semicolon => ";",
        Key::Apostrophe => "'",
        Key::Comma => ",",
        Key::Period => ".",
        Key::Slash => "/",
        Key::Backspace => "⌫",
        Key::Escape => "Esc",
        Key::PageUp => "PgUp",
        Key::PageDown => "PgDn",
        Key::Up => "↑",
        Key::Down => "↓",
        Key::Left => "←",
        Key::Right => "→",
        Key::Control => "Ctrl",
        Key::RightControl => "Ctrl R",
        Key::RightAlt => "Alt R",
        Key::RightShift => "⇧ R",
        _ => return format!("{key:?}"),
    }
    .into()
}

pub(super) fn layer_name(fn_layer: bool) -> &'static str {
    if fn_layer {
        "Fn 层"
    } else {
        "基础层"
    }
}
