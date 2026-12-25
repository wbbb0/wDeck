use super::*;
use wdeck_input::TriggerConfig;
use wdeck_protocol::Emphasis;

impl Layouts {
    pub(super) fn publish(&mut self, db: &Connection, live: bool) -> Result<LayoutEffect> {
        let mut model = match &self.view {
            View::Closed => return Ok(LayoutEffect::default()),
            View::Main => self.main_page(db)?,
            View::SystemSpeed | View::Sensitivity(_) => self.speed_page(db)?,
            View::Launch => self.launch_page(db)?,
            View::NewLayout => self.creation_page(db)?,
            View::Effective => self.effective_page(db)?,
            View::Library => self.library_page(db)?,
            View::Preset(id) => self.preset_page(db, id)?,
            View::Copy(id) | View::Rename(id) => {
                let name = if id == store::VN_EXAMPLE_ID {
                    store::VN_EXAMPLE_NAME.to_owned()
                } else {
                    store::resolve(db, id)?.1
                };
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
                    model.page.note = if id == store::VN_EXAMPLE_ID {
                        "创建可编辑副本，继承桌面键鼠并预填阅读映射。".into()
                    } else {
                        format!("从 {name} 继承。未修改的项目会随来源布局更新。")
                    };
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
            View::Editor => self.editor_page(db)?,
            View::Button(button) => self.binding_page(*button)?,
            View::Stick(right) => self.stick_page(*right)?,
            View::Devices => self.devices_page(),
            View::Test(device) => self.test_page(*device)?,
            View::Calibration(device, axis) => self.calibration_page(*device, *axis)?,
        };
        if matches!(self.view, View::Launch) {
            model.add(Field::new("layout.back", "取消").cancel(), Action::Back);
        } else if !matches!(self.view, View::SystemSpeed | View::Sensitivity(_)) {
            model.button("layout.back", "返回", Action::Back);
        }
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

    fn launch_page(&self, db: &Connection) -> Result<Model> {
        let mut m = Model::page("layout.launch", "选择游戏按键布局");
        m.page.style = Style::Dialog;
        let mut names = vec![format!("跟随默认 · {}", self.name(db, None)?)];
        let mut ids = vec![None];
        if self.native {
            names.push(store::XBOX_NAME.into());
            ids.push(Some(store::XBOX_ID.into()));
        }
        for layout in store::list(db, self.allow_virtual_gamepad)? {
            names.push(layout.name);
            ids.push(Some(layout.id));
        }
        let index = ids
            .iter()
            .position(|id| *id == self.selected)
            .ok_or(LayoutError::Changed)?;
        m.page.note = if self.selected.as_deref() == Some(store::XBOX_ID) {
            "直通内置手柄，Home 和侧栏键保留。仅限单游戏，后台程序也可能读取手柄。".into()
        } else {
            "记住本次选择。以后可在游戏菜单中更改。".into()
        };
        m.add(
            Field::new("layout.pick", "按键预设").choice(names, index),
            Action::Select(ids),
        );
        m.button("layout.new", "新增预设", Action::Open(View::NewLayout));
        m.add(
            Field::new("layout.launch", "保存并启动").confirm(Emphasis::Primary),
            Action::Launch,
        );
        Ok(m)
    }

    fn creation_page(&self, db: &Connection) -> Result<Model> {
        let mut m = Model::page("layout.create", "新增按键预设");
        m.page.style = Style::Dialog;
        let mut names = vec![store::VN_EXAMPLE_NAME.to_owned()];
        let mut ids = vec![store::VN_EXAMPLE_ID.to_owned()];
        for layout in store::list(db, false)? {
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
        let game = self.owner.is_some();
        let title = if game {
            "游戏按键布局"
        } else {
            "按键布局管理"
        };
        let mut model = Model::page("layout.main", title);
        let current = store::assigned_id(db, self.owner.as_deref())?;
        let effective = self.summary(db, self.owner.as_deref())?;
        let available = store::list(db, self.allow_virtual_gamepad)?;
        let mut names = Vec::new();
        let mut ids = Vec::new();
        if game {
            names.push("跟随默认布局".into());
            ids.push(None);
            if self.native {
                names.push(store::XBOX_NAME.into());
                ids.push(Some(store::XBOX_ID.into()));
            }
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
        let native = self.native && ids[selected].as_deref() == Some(store::XBOX_ID);
        model.add(
            Field::new("layout.assign", if game { "关联布局" } else { "默认布局" })
                .choice(names, selected),
            Action::Association(ids),
        );
        if native {
            model.page.note =
                "原样传递内置 Xbox 手柄，不应用键鼠覆盖。仅限单游戏，后台程序也可能读取手柄。"
                    .into();
            model.button(
                "layout.devices",
                "按键测试与校准",
                Action::Open(View::Devices),
            );
            return Ok(model);
        }
        model.add(
            Field::new(
                "layout.effective",
                if game {
                    "游戏内映射"
                } else {
                    "外部窗口默认映射"
                },
            )
            .value(effective.name)
            .note(effective.detail)
            .action(),
            Action::Open(View::Effective),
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
            "layout.speed",
            "全局摇杆鼠标灵敏度",
            Action::Open(View::Sensitivity(None)),
        );
        model.button(
            "layout.devices",
            "按键测试与校准",
            Action::Open(View::Devices),
        );
        Ok(model)
    }

    fn effective_page(&self, db: &Connection) -> Result<Model> {
        let (selection, layout) = self.resolved(db, self.owner.as_deref())?;
        let summary = summary(selection, &layout);
        let mut model = Model::page("layout.effective", summary.name);
        model.page.note = summary.detail;
        for &button in Button::ALL.iter().filter(|button| !button.reserved()) {
            model.page.push(
                Field::new(format!("layout.effective.{button:?}"), button_name(button))
                    .value(binding_name(&layout.preset.binding(button)))
                    .note(source(&layout, |patch| {
                        patch.bindings.contains_key(&button)
                    }))
                    .readonly(),
            );
        }
        for (key, label, value, origin) in [
            (
                "left",
                "左摇杆",
                stick_value(layout.preset.left_stick),
                source(&layout, |patch| patch.left_stick.is_some()),
            ),
            (
                "right",
                "右摇杆",
                stick_value(layout.preset.right_stick),
                source(&layout, |patch| patch.right_stick.is_some()),
            ),
            (
                "triggers",
                "扳机阈值",
                trigger_value(layout.preset.triggers),
                source(&layout, |patch| patch.triggers.is_some()),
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

    fn library_page(&self, db: &Connection) -> Result<Model> {
        let mut model = Model::page("layout.library", "预设库");
        let layouts = store::list(db, self.allow_virtual_gamepad)?;
        let names: BTreeMap<_, _> = layouts
            .iter()
            .map(|layout| (layout.id.clone(), layout.name.clone()))
            .collect();
        model.add(
            Field::new(
                format!("layout.preset.{}", store::VN_EXAMPLE_ID),
                store::VN_EXAMPLE_NAME,
            )
            .note("复制后可编辑 · X/Y 滚轮 · 左摇杆精细移动")
            .action(),
            Action::Open(View::Preset(store::VN_EXAMPLE_ID.into())),
        );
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
        let example = id == store::VN_EXAMPLE_ID;
        let builtin = matches!(id, store::DESKTOP_ID | store::GAMEPAD_ID);
        let (mut preset, name, comparison) = if builtin {
            let (preset, name) = store::resolve(db, id)?;
            (preset, name, None)
        } else {
            let (name, base, patch) = if example {
                (
                    store::VN_EXAMPLE_NAME.into(),
                    store::DESKTOP_ID.into(),
                    store::vn_example(),
                )
            } else {
                let row = store::row(db, id)?;
                (row.name, row.base, row.patch)
            };
            let (lower, base) = store::resolve(db, &base)?;
            (
                patch.apply(lower.clone())?,
                name,
                Some((lower, base, patch)),
            )
        };
        if !example && !builtin {
            crate::speed::Speed::resolve(db, id)?.apply(&mut preset);
        }
        let mut model = Model::page("layout.preset", name);
        if !example && !builtin && preset.mode == OutputMode::KeyboardMouse {
            model.button(
                "layout.speed",
                "摇杆鼠标灵敏度",
                Action::Open(View::Sensitivity(Some(id.into()))),
            );
        }
        if let Some((_, base, patch)) = &comparison {
            model.page.note = format!("继承 {base} · {} 项覆盖", patch.len());
        }
        model.page.push(
            Field::new("layout.mode", "输出方式")
                .value(mode_name(preset.mode))
                .readonly(),
        );
        model.button(
            "layout.copy",
            if example {
                "复制为我的布局"
            } else {
                "复制并继承"
            },
            Action::Open(View::Copy(id.to_owned())),
        );
        if !example && !builtin {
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
        let defaults = [
            Button::South,
            Button::East,
            Button::LeftShoulder,
            Button::LeftTrigger,
        ];
        for &button in Button::ALL {
            let mut field = Field::new(format!("layout.preview.{button:?}"), button_name(button))
                .value(binding_name(&preset.binding(button)))
                .readonly();
            if let Some((lower, _, patch)) = &comparison {
                let patched = patch.bindings.contains_key(&button);
                if !patched && !defaults.contains(&button) {
                    continue;
                }
                field = field.note(difference(patched, || binding_name(&lower.binding(button))));
            } else if !defaults.contains(&button) {
                continue;
            }
            model.page.push(field);
        }
        if let Some((lower, _, patch)) = comparison {
            for (key, label, value, inherited, patched) in [
                (
                    "left",
                    "左摇杆",
                    stick_value(preset.left_stick),
                    stick_value(lower.left_stick),
                    patch.left_stick.is_some(),
                ),
                (
                    "right",
                    "右摇杆",
                    stick_value(preset.right_stick),
                    stick_value(lower.right_stick),
                    patch.right_stick.is_some(),
                ),
                (
                    "triggers",
                    "扳机阈值",
                    trigger_value(preset.triggers),
                    trigger_value(lower.triggers),
                    patch.triggers.is_some(),
                ),
            ] {
                model.page.push(
                    Field::new(format!("layout.preview.{key}"), label)
                        .value(value)
                        .note(difference(patched, || inherited))
                        .readonly(),
                );
            }
        }
        Ok(model)
    }

    fn editor_page(&self, db: &Connection) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let mut preset = draft.patch.apply(draft.lower.clone())?;
        let speed = match &draft.target {
            EditTarget::New(id) if id == store::VN_EXAMPLE_ID => Some(crate::speed::Speed::READING),
            EditTarget::New(_) => Some(crate::speed::Speed::global(db)?),
            EditTarget::Named(id) => Some(crate::speed::Speed::resolve(db, id)?),
            EditTarget::Owner(_) | EditTarget::Temporary(_) => {
                store::configured(db, self.owner.as_deref(), self.allow_virtual_gamepad)?
                    .1
                    .speed
            }
        };
        if let Some(speed) = speed {
            speed.apply(&mut preset);
        }
        let mut model = Model::page("layout.editor", draft.title.clone());
        model.page.note = "保存后应用修改。继承项随来源布局更新。".into();
        model.add(
            Field::new("layout.save", "保存布局").confirm(Emphasis::Primary),
            Action::Save,
        );
        for &button in Button::ALL.iter().filter(|button| !button.reserved()) {
            let field = Field::new(format!("layout.button.{button:?}"), button_name(button))
                .value(binding_name(&preset.binding(button)))
                .note(difference(
                    draft.patch.bindings.contains_key(&button),
                    || binding_name(&draft.lower.binding(button)),
                ))
                .action();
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
                .value(stick_value(stick))
                .note(difference(patched, || {
                    stick_value(if right {
                        draft.lower.right_stick
                    } else {
                        draft.lower.left_stick
                    })
                }))
                .action(),
                Action::Open(View::Stick(right)),
            );
        }
        let position = |level: f32| (level * 100.0).round() as i32;
        model.add(
            Field::new("layout.trigger.press", "扳机按下阈值 %")
                .note(difference(draft.patch.triggers.is_some(), || {
                    format!("{}%", position(draft.lower.triggers.press))
                }))
                .range(
                    position(preset.triggers.release) + 1,
                    100,
                    1,
                    position(preset.triggers.press),
                ),
            Action::TriggerValue(true),
        );
        model.add(
            Field::new("layout.trigger.release", "扳机释放阈值 %")
                .note(difference(draft.patch.triggers.is_some(), || {
                    format!("{}%", position(draft.lower.triggers.release))
                }))
                .range(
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
                ("up", "滚轮上", 0, -1),
                ("down", "滚轮下", 0, 1),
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
        if stick.mode == StickMode::Scroll {
            let max = 60;
            model.add(
                Field::new("layout.stick.speed", "滚轮速度").range(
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
        model.page.note =
            "此处显示实际输入和所选布局的映射。测试期间拦截普通手柄输入。用触摸、鼠标或键盘返回。"
                .into();
        for &button in &device.buttons {
            let state = match self.live.buttons.get(&button) {
                Some(true) => "按下",
                Some(false) => "已松开",
                None => "等待输入",
            };
            let mut field = Field::new(
                format!("layout.test.button.{button:?}"),
                button_name(button),
            )
            .value(state)
            .readonly();
            if button.reserved() {
                field = field.note("系统快捷键仍可用");
            } else if let Some(preset) = &self.live.preset {
                field = field.note(format!(
                    "布局输出：{}",
                    binding_name(&preset.binding(button))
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

pub(super) fn summary(
    selection: store::Selection,
    layout: &store::ResolvedLayout,
) -> LayoutSummary {
    let selection = match selection {
        store::Selection::Installation => "游戏专用布局",
        store::Selection::Default => "默认布局",
        store::Selection::Fallback => "所选布局不可用，已回退",
    };
    let mut detail = format!("{selection} · {}", mode_name(layout.preset.mode));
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
        name: layout.name.clone(),
        detail,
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

fn difference(patched: bool, inherited: impl FnOnce() -> String) -> String {
    if patched {
        format!("已覆盖 · 继承值 {}", inherited())
    } else {
        "继承".into()
    }
}

fn mode_name(mode: OutputMode) -> &'static str {
    match mode {
        OutputMode::Native => "Xbox 手柄直通",
        OutputMode::Gamepad => "手柄输出",
        OutputMode::KeyboardMouse => "键鼠输出",
    }
}

fn stick_value(stick: StickConfig) -> String {
    let mode = stick_name(stick.mode);
    let mut value = match stick.mode {
        StickMode::Mouse => format!("{mode} · {} px/s", stick.speed),
        StickMode::Scroll => format!("{mode} · {} 格/秒", stick.speed),
        _ => mode.into(),
    };
    if stick.mode != StickMode::Disabled {
        value.push_str(&format!(" · 曲线 {}", stick.exponent));
    }
    value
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
    }
}
