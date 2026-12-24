use super::*;
use wdeck_protocol::Emphasis;

impl Layouts {
    pub(super) fn publish(&mut self, db: &Connection, live: bool) -> Result<LayoutEffect> {
        let mut model = match &self.view {
            View::Closed => return Ok(LayoutEffect::default()),
            View::Main => self.main_page(db)?,
            View::Library => self.library_page(db)?,
            View::Preset(id) => self.preset_page(db, id)?,
            View::Copy(id) | View::Rename(id) => {
                let (_, name) = store::resolve(db, id)?;
                let copy = matches!(self.view, View::Copy(_));
                let mut model = Model::page(
                    "layout.name",
                    if copy {
                        "复制布局"
                    } else {
                        "重命名布局"
                    },
                );
                model.page.style = Style::Dialog;
                if copy {
                    model.page.note = format!("从 {name} 继承。保留未修改项目与来源一致。");
                    model.add(
                        Field::new("layout.name", "新布局名称").edit(64).primary(),
                        Action::Copy(id.clone()),
                    );
                } else {
                    model.add(
                        Field::new("layout.name", "布局名称")
                            .value(name)
                            .edit(64)
                            .primary(),
                        Action::Rename(id.clone()),
                    );
                }
                model
            }
            View::Delete(id) => {
                let (_, name) = store::resolve(db, id)?;
                let mut model = Model::page("layout.delete", "删除自定义布局");
                model.page.style = Style::Confirm;
                model.page.note = format!("删除 {name}？");
                model.add(
                    Field::new("layout.delete", "确认删除").confirm(Emphasis::Danger),
                    Action::Delete(id.clone()),
                );
                model
            }
            View::Editor => self.editor_page()?,
            View::Button(button) => self.binding_page(*button)?,
            View::Stick(right) => self.stick_page(*right)?,
            View::Devices => self.devices_page(),
            View::Test(device) => self.test_page(*device)?,
            View::Calibration(device, axis) => self.calibration_page(*device, *axis)?,
        };
        model.button("layout.back", "返回", Action::Back);
        if !live {
            self.revision = self.revision.saturating_add(1);
        }
        model.page.revision = self.revision;
        let effect = LayoutEffect {
            page: Some(model.page.clone()),
            ..LayoutEffect::default()
        };
        self.active = Some(model);
        Ok(effect)
    }

    fn main_page(&self, db: &Connection) -> Result<Model> {
        let game = self.owner.is_some();
        let title = if game {
            "游戏按键布局"
        } else {
            "按键布局管理"
        };
        let mut model = Model::page("layout.main", title);
        let current = store::assigned_id(db, self.owner.as_deref())?;
        let effective = self.name(db, self.owner.as_deref())?;
        let available = store::list(db, self.allow_virtual_gamepad)?;
        let mut names = Vec::new();
        let mut ids = Vec::new();
        if game {
            names.push("跟随默认布局".into());
            ids.push(None);
        }
        for layout in available {
            ids.push(Some(layout.id));
            names.push(layout.name);
        }
        let index = ids.iter().position(|id| *id == current);
        let selected = if let Some(index) = index {
            index
        } else {
            names.push("当前配置在此会话不可用".into());
            ids.push(current);
            ids.len() - 1
        };
        model.add(
            Field::new("layout.assign", if game { "关联布局" } else { "默认布局" })
                .choice(names, selected)
                .note(format!("当前生效：{effective}")),
            Action::Association(ids),
        );
        if let Some(owner) = self.owner.clone() {
            model.button(
                "layout.owner_edit",
                "编辑游戏覆盖",
                Action::Edit(EditTarget::Owner(owner)),
            );
        }
        model.button(
            "layout.temporary_edit",
            "编辑本次覆盖",
            Action::Edit(EditTarget::Temporary(self.owner.clone())),
        );
        if self.temporary.contains_key(&self.owner) {
            model.button(
                "layout.temporary_clear",
                "撤销本次覆盖",
                Action::ClearTemporary,
            );
        }
        model.button("layout.library", "预设库", Action::Open(View::Library));
        model.button(
            "layout.devices",
            "按键测试与校准",
            Action::Open(View::Devices),
        );
        Ok(model)
    }

    fn library_page(&self, db: &Connection) -> Result<Model> {
        let mut model = Model::page("layout.library", "预设库");
        let layouts = store::list(db, self.allow_virtual_gamepad)?;
        let names: BTreeMap<_, _> = layouts
            .iter()
            .map(|layout| (layout.id.clone(), layout.name.clone()))
            .collect();
        for layout in layouts {
            let detail = if let Some(base) = layout.base.as_ref() {
                format!("继承自 {}", names.get(base).map_or(base, |name| name))
            } else if layout.mode == OutputMode::Gamepad {
                "内置 · 手柄输出".into()
            } else {
                "内置 · 键鼠输出".into()
            };
            model.add(
                Field::new(format!("layout.preset.{}", layout.id), layout.name)
                    .note(detail)
                    .action(),
                Action::Open(View::Preset(layout.id)),
            );
        }
        Ok(model)
    }

    fn preset_page(&self, db: &Connection, id: &str) -> Result<Model> {
        let (preset, name) = store::resolve(db, id)?;
        let mut model = Model::page("layout.preset", name);
        let mode = if preset.mode == OutputMode::Gamepad {
            "手柄输出"
        } else {
            "键鼠输出"
        };
        model
            .page
            .push(Field::new("layout.mode", "输出方式").value(mode).readonly());
        model.button(
            "layout.copy",
            "复制并继承",
            Action::Open(View::Copy(id.to_owned())),
        );
        if !matches!(id, store::DESKTOP_ID | store::GAMEPAD_ID) {
            if preset.mode == OutputMode::KeyboardMouse || self.allow_virtual_gamepad {
                model.button(
                    "layout.edit",
                    "编辑",
                    Action::Edit(EditTarget::Named(id.to_owned())),
                );
            }
            model.button(
                "layout.rename",
                "重命名",
                Action::Open(View::Rename(id.to_owned())),
            );
            model.button(
                "layout.delete",
                "删除",
                Action::Open(View::Delete(id.to_owned())),
            );
        }
        let bindings = [
            Button::South,
            Button::East,
            Button::LeftShoulder,
            Button::LeftTrigger,
        ];
        for button in bindings {
            model.page.push(
                Field::new(format!("layout.preview.{button:?}"), button_name(button))
                    .value(binding_name(&preset.binding(button)))
                    .readonly(),
            );
        }
        Ok(model)
    }

    fn editor_page(&self) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let preset = draft.patch.apply(draft.lower.clone())?;
        let mut model = Model::page("layout.editor", draft.title.clone());
        model.page.note = "保存后应用修改。继承项随来源布局更新。".into();
        model.add(
            Field::new("layout.save", "保存布局").confirm(Emphasis::Primary),
            Action::Save,
        );
        for &button in Button::ALL.iter().filter(|button| !button.reserved()) {
            let mut field = Field::new(format!("layout.button.{button:?}"), button_name(button))
                .value(binding_name(&preset.binding(button)))
                .action();
            if !draft.patch.bindings.contains_key(&button) {
                field.detail = "继承".into();
            }
            model.add(field, Action::Open(View::Button(button)));
        }
        for (right, name, stick, patched) in [
            (
                false,
                "左摇杆",
                preset.left_stick,
                draft.patch.left_stick.is_some(),
            ),
            (
                true,
                "右摇杆",
                preset.right_stick,
                draft.patch.right_stick.is_some(),
            ),
        ] {
            model.add(
                Field::new(
                    if right {
                        "layout.stick.right"
                    } else {
                        "layout.stick.left"
                    },
                    name,
                )
                .value(stick_name(stick.mode))
                .note(if patched { "已覆盖" } else { "继承" })
                .action(),
                Action::Open(View::Stick(right)),
            );
        }
        let position = |level: f32| (level * 100.0).round() as i32;
        model.add(
            Field::new("layout.trigger.press", "扳机按下阈值 %").range(
                position(preset.triggers.release) + 1,
                100,
                1,
                position(preset.triggers.press),
            ),
            Action::TriggerValue(true),
        );
        model.add(
            Field::new("layout.trigger.release", "扳机释放阈值 %").range(
                0,
                position(preset.triggers.press) - 1,
                1,
                position(preset.triggers.release),
            ),
            Action::TriggerValue(false),
        );
        if draft.patch.triggers.is_some() {
            model.button(
                "layout.trigger.inherit",
                "继承扳机阈值",
                Action::TriggerReset,
            );
        }
        Ok(model)
    }

    fn binding_page(&self, button: Button) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let current = draft.patch.apply(draft.lower.clone())?.binding(button);
        let mut model = Model::page("layout.binding", format!("{}的绑定", button_name(button)));
        model.page.note = format!("当前：{}", binding_name(&current));
        model.button(
            "layout.binding.inherit",
            format!("继承 {}", binding_name(&draft.lower.binding(button))),
            Action::Binding(button, None),
        );
        model.button(
            "layout.binding.disable",
            "显式禁用",
            Action::Binding(button, Some(Binding::Disabled)),
        );
        if draft.lower.mode == OutputMode::KeyboardMouse {
            let value = match current {
                Binding::Key { key } => format!("{key:?}"),
                Binding::Chord { keys } => keys
                    .iter()
                    .map(|key| format!("{key:?}"))
                    .collect::<Vec<_>>()
                    .join("+"),
                _ => String::new(),
            };
            model.add(
                Field::new("layout.binding.keys", "按键或组合键")
                    .note("例如 Enter、Ctrl+Shift+S")
                    .value(value)
                    .edit(100),
                Action::Keys(button),
            );
            for &mouse in MouseButton::ALL {
                model.button(
                    &format!("layout.binding.mouse.{mouse:?}"),
                    mouse_name(mouse),
                    Action::Binding(button, Some(Binding::MouseButton { button: mouse })),
                );
            }
            for (key, title, horizontal, vertical) in [
                ("up", "滚轮上", 0, 1),
                ("down", "滚轮下", 0, -1),
                ("left", "滚轮左", -1, 0),
                ("right", "滚轮右", 1, 0),
            ] {
                model.button(
                    &format!("layout.binding.scroll.{key}"),
                    title,
                    Action::Binding(
                        button,
                        Some(Binding::Scroll {
                            horizontal,
                            vertical,
                        }),
                    ),
                );
            }
        } else {
            for &output in Button::ALL.iter().filter(|button| !button.reserved()) {
                model.button(
                    &format!("layout.binding.pad.{output:?}"),
                    button_name(output),
                    Action::Binding(button, Some(Binding::GamepadButton { button: output })),
                );
            }
        }
        Ok(model)
    }

    fn stick_page(&self, right: bool) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.patch.apply(draft.lower.clone())?;
        let stick = if right {
            effective.right_stick
        } else {
            effective.left_stick
        };
        let title = if right { "右摇杆" } else { "左摇杆" };
        let mut model = Model::page("layout.stick", title);
        let modes = if draft.lower.mode == OutputMode::Gamepad {
            vec![StickMode::Disabled, StickMode::Gamepad]
        } else {
            vec![StickMode::Disabled, StickMode::Mouse, StickMode::Scroll]
        };
        let index = modes
            .iter()
            .position(|mode| *mode == stick.mode)
            .ok_or(LayoutError::InvalidBinding)?;
        model.add(
            Field::new("layout.stick.mode", "摇杆输出")
                .choice(modes.iter().map(|mode| stick_name(*mode)), index),
            Action::StickMode(right, modes),
        );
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
        if matches!(stick.mode, StickMode::Mouse | StickMode::Scroll) {
            let max = if stick.mode == StickMode::Mouse {
                4000
            } else {
                60
            };
            model.add(
                Field::new("layout.stick.speed", "移动速度").range(
                    1,
                    max,
                    1,
                    stick.speed.round() as i32,
                ),
                Action::StickValue(right, "speed"),
            );
        }
        model.add(
            Field::new("layout.stick.exponent", "曲线指数 × 100").range(
                25,
                500,
                1,
                (stick.exponent * 100.0).round() as i32,
            ),
            Action::StickValue(right, "exponent"),
        );
        model.add(
            Field::new("layout.stick.invert", "反转纵轴").toggle(stick.invert_y),
            Action::StickValue(right, "invert"),
        );
        model.button(
            "layout.stick.inherit",
            "恢复继承",
            Action::StickReset(right),
        );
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
                .action(),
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
        model.page.note = "测试消耗普通手柄输入。用触摸、鼠标或键盘返回。系统快捷键仍可用。".into();
        for &button in &device.buttons {
            let state = match self.live.buttons.get(&button) {
                Some(true) => "按下",
                Some(false) => "已松开",
                None => "等待输入",
            };
            model.page.push(
                Field::new(
                    format!("layout.test.button.{button:?}"),
                    button_name(button),
                )
                .value(state)
                .readonly(),
            );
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
                    .action(),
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
            format!("先完全松开扳机并记录静止位置，再按到底后松开。{persistence}")
        } else {
            format!("先松开摇杆并记录中位，再把此轴分别推到两端。{persistence}")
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

fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|char| {
            !char.is_control() && !matches!(char, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(100)
        .collect()
}

fn button_name(button: Button) -> &'static str {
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

fn stick_name(mode: StickMode) -> &'static str {
    match mode {
        StickMode::Disabled => "禁用",
        StickMode::Mouse => "移动鼠标",
        StickMode::Scroll => "滚轮",
        StickMode::Gamepad => "手柄轴输出",
    }
}

fn mouse_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "鼠标左键",
        MouseButton::Middle => "鼠标中键",
        MouseButton::Right => "鼠标右键",
        MouseButton::Back => "鼠标后退键",
        MouseButton::Forward => "鼠标前进键",
    }
}

fn binding_name(binding: &Binding) -> String {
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
        } => format!("滚轮 {horizontal:+}/{vertical:+}"),
        Binding::GamepadButton { button } => format!("手柄 {}", button_name(*button)),
    }
}
