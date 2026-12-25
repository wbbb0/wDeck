use super::{
    views::{binding_name, button_name, difference, mouse_name, stick_name, stick_value},
    *,
};
use crate::speed::Speed;
use wdeck_protocol::{DeviceMap, Emphasis, MapItem, Nav};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BindingTab {
    Mouse,
    MainKeys,
    FunctionKeys,
    Gamepad,
}

impl BindingTab {
    const KEYBOARD_MOUSE: [Self; 3] = [Self::Mouse, Self::MainKeys, Self::FunctionKeys];

    fn title(self) -> &'static str {
        match self {
            Self::Mouse => "鼠标",
            Self::MainKeys => "键盘主区",
            Self::FunctionKeys => "键盘功能区",
            Self::Gamepad => "手柄",
        }
    }
}

impl Layouts {
    pub(super) fn editor_page(&self, db: &Connection) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let mut preset = draft.patch.apply(draft.lower.clone())?;
        if let Some(speed) = self.editor_speed(db, draft)? {
            speed.apply(&mut preset);
        }
        let mut model = Model::page("layout.editor", draft.title.clone());
        model.add(
            Field::new("layout.save", "保存布局").confirm(Emphasis::Primary),
            Action::Save,
        );
        if preset.mode == OutputMode::KeyboardMouse {
            model.button("layout.layer", "切换编辑层", Action::ChangeLayer);
        }
        model.button(
            "layout.options",
            "布局选项",
            Action::Open(View::EditorOptions),
        );

        let mut items = Vec::new();
        let binding_tab = if preset.mode == OutputMode::KeyboardMouse {
            BindingTab::MainKeys
        } else {
            BindingTab::Gamepad
        };
        let parts = self.editable_buttons().map(MapPart::Button).chain(
            [false, true]
                .into_iter()
                .filter(|&right| self.has_stick(right))
                .map(MapPart::Stick),
        );
        for part in parts {
            let modifier = part.is_fn_source(&preset);
            let (key, id, label, view) = match part {
                MapPart::Button(button) => (
                    format!("layout.button.{button:?}"),
                    format!("{button:?}"),
                    self.device_button_name(button),
                    if modifier {
                        View::EditorOptions
                    } else {
                        View::Button(button, binding_tab)
                    },
                ),
                MapPart::Stick(false) => (
                    "layout.stick.left".into(),
                    "left".into(),
                    "左摇杆",
                    View::Stick(false),
                ),
                MapPart::Stick(true) => (
                    "layout.stick.right".into(),
                    "right".into(),
                    "右摇杆",
                    View::Stick(true),
                ),
            };
            let mut reset = String::new();
            let overridden = !modifier && part.overridden(draft, &preset);
            if overridden {
                reset = format!("layout.reset.{id}");
                model.button(&reset, "恢复默认", Action::Open(View::Reset(part)));
            }
            let note = if modifier {
                "更改或取消 Fn 修饰键".into()
            } else {
                difference(overridden, || {
                    part.value(
                        if draft.fn_layer {
                            &preset
                        } else {
                            &draft.lower
                        },
                        false,
                    )
                })
            };
            model.add(
                Field::new(&key, label)
                    .value(part.map_value(&preset, draft.fn_layer))
                    .note(note)
                    .action(),
                Action::Open(view),
            );
            items.push(MapItem {
                key,
                reset,
                other: part.map_value(&preset, !draft.fn_layer),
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
        let preset = draft.patch.apply(draft.lower.clone())?;
        let mut model = Model::page("layout.options", "布局选项");
        if preset.mode == OutputMode::KeyboardMouse {
            if self
                .active
                .as_ref()
                .is_none_or(|active| active.page.id != model.page.id)
            {
                model.page.cursor = "layout.fn.source".into();
            }
            let mut sources = vec![None];
            sources.extend(self.editable_buttons().map(Some));
            if preset.fn_button.is_some() && !sources.contains(&preset.fn_button) {
                sources.push(preset.fn_button);
            }
            let index = sources
                .iter()
                .position(|source| *source == preset.fn_button)
                .unwrap_or(0);
            let source_label = |source: &Option<Button>| match source {
                Some(button) if self.has_editable_button(*button) => {
                    self.device_button_name(*button).into()
                }
                Some(button) => format!("{}（此机型不可用）", button_name(*button)),
                None => "未分配".into(),
            };
            model.add(
                Field::new("layout.fn.source", "Fn 修饰键")
                    .note("按住时使用 Fn 层。")
                    .choice(sources.iter().map(source_label), index),
                Action::FnSource(sources),
            );
        } else {
            model.page.push(
                Field::new("layout.fn.source", "Fn 修饰键")
                    .value("Fn 仅可用于键鼠输出")
                    .readonly(),
            );
        }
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
        let mut current = draft.patch.apply(draft.lower.clone())?;
        if !part.overridden(draft, &current) {
            return Err(LayoutError::Changed);
        }
        let mut patch = draft.patch.clone();
        part.reset(&mut patch, &draft.lower, draft.fn_layer);
        let mut restored = patch.apply(draft.lower.clone())?;
        if let Some(speed) = self.editor_speed(db, draft)? {
            speed.apply(&mut current);
            speed.apply(&mut restored);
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
        let target = if draft.fn_layer {
            "继承基础层"
        } else {
            "默认"
        };
        let (old_value, restored_value) = match part {
            MapPart::Button(_) => (
                part.value(&current, draft.fn_layer),
                part.value(&restored, draft.fn_layer),
            ),
            MapPart::Stick(right) => {
                let index = usize::from(right);
                let old = current.stick_for_layer(index, draft.fn_layer);
                let new = restored.stick_for_layer(index, draft.fn_layer);
                (
                    changed_stick_value(old, old, new),
                    changed_stick_value(new, old, new),
                )
            }
        };
        model.page.note = format!("当前：{old_value}\n{target}：{restored_value}",);
        model.add(
            Field::new("layout.reset.confirm", "恢复").confirm(Emphasis::Primary),
            Action::ConfirmReset(part),
        );
        Ok(model)
    }

    pub(super) fn binding_page(&self, button: Button, tab: BindingTab) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let preset = draft.patch.apply(draft.lower.clone())?;
        let current = preset.binding_for_layer(button, draft.fn_layer);
        let mut model = Model::page(
            "layout.binding",
            format!("{}的绑定", self.device_button_name(button)),
        );
        model.page.note = format!(
            "{} · {} · 当前：{}",
            layer_name(draft.fn_layer),
            tab.title(),
            binding_name(&current),
        );
        let inherited = if draft.fn_layer {
            preset.binding(button)
        } else {
            draft.lower.binding(button)
        };
        model.button(
            "layout.binding.inherit",
            format!("继承 {}", binding_name(&inherited)),
            Action::Binding(button, None),
        );
        let mut disable = Field::new("layout.binding.disable", "显式禁用").action();
        disable.inline = true;
        model.add(disable, Action::Binding(button, Some(Binding::Disabled)));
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
            let mut combo = Field::new("layout.binding.keys", "按键或组合键")
                .note("例如 Enter、Ctrl+Shift+S")
                .value(value)
                .edit(100);
            combo.inline = true;
            model.add(combo, Action::Keys(button));
            let tabs = BindingTab::KEYBOARD_MOUSE;
            let index = tabs
                .iter()
                .position(|&candidate| candidate == tab)
                .ok_or(LayoutError::Changed)?;
            for (key, nav, offset) in [
                ("layout.binding.prev", Nav::Lb, tabs.len() - 1),
                ("layout.binding.next", Nav::Rb, 1),
            ] {
                let next = tabs[(index + offset) % tabs.len()];
                model.add(
                    Field::new(key, next.title())
                        .action()
                        .footer(nav, Emphasis::Normal),
                    Action::Open(View::Button(button, next)),
                );
            }
        }
        add_binding_targets(&mut model, button, tab);
        Ok(model)
    }

    pub(super) fn stick_page(&self, right: bool) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.patch.apply(draft.lower.clone())?;
        let stick = effective.stick_for_layer(usize::from(right), draft.fn_layer);
        let title = if right { "右摇杆" } else { "左摇杆" };
        let mut model = Model::page("layout.stick", title);
        model.page.note = layer_name(draft.fn_layer).into();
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
        let inherited = if draft.fn_layer {
            effective.stick_for_layer(usize::from(right), false)
        } else {
            draft.lower.stick_for_layer(usize::from(right), false)
        };
        model.button(
            "layout.stick.inherit",
            format!("继承 {}", stick_value(inherited)),
            Action::StickReset(right),
        );
        Ok(model)
    }

    fn editor_speed(&self, db: &Connection, draft: &Draft) -> Result<Option<Speed>> {
        match &draft.target {
            EditTarget::New(id) if id == store::VN_EXAMPLE_ID => Ok(Some(Speed::READING)),
            EditTarget::New(_) => Speed::global(db).map(Some),
            EditTarget::Named(id) => Speed::resolve(db, id).map(Some),
            EditTarget::Owner(_) | EditTarget::Temporary(_) => {
                Ok(
                    store::configured(db, self.owner.as_deref(), self.allow_virtual_gamepad)?
                        .1
                        .speed,
                )
            }
        }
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
            _ => button_name(button),
        }
    }
}

fn changed_stick_value(stick: StickConfig, old: StickConfig, new: StickConfig) -> String {
    let mut values = Vec::new();
    if old.mode != new.mode || old.speed != new.speed || old.exponent != new.exponent || old == new
    {
        values.push(stick_value(stick));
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
    fn is_fn_source(self, preset: &Preset) -> bool {
        matches!(self, Self::Button(button) if preset.fn_button == Some(button))
    }

    fn map_value(self, preset: &Preset, fn_layer: bool) -> String {
        if self.is_fn_source(preset) {
            "Fn 修饰键".into()
        } else {
            self.value(preset, fn_layer)
        }
    }

    fn value(self, preset: &Preset, fn_layer: bool) -> String {
        match self {
            Self::Button(button) => binding_name(&preset.binding_for_layer(button, fn_layer)),
            Self::Stick(right) => stick_value(preset.stick_for_layer(usize::from(right), fn_layer)),
        }
    }

    fn has_fn_override(self, preset: &Preset) -> bool {
        match self {
            Self::Button(button) => preset.fn_bindings.contains_key(&button),
            Self::Stick(right) => fn_stick(preset, right).is_some(),
        }
    }
}

fn add_binding_targets(model: &mut Model, button: Button, tab: BindingTab) {
    match tab {
        BindingTab::MainKeys | BindingTab::FunctionKeys => {
            let rows = if tab == BindingTab::MainKeys {
                MAIN_KEYS
            } else {
                FUNCTION_KEYS
            };
            for row in rows {
                for (index, &key) in row.iter().enumerate() {
                    let mut field = Field::new(
                        format!("layout.binding.key.{key:?}"),
                        keyboard_target_name(key),
                    )
                    .action();
                    field.inline = index > 0;
                    model.add(field, Action::Binding(button, Some(Binding::Key { key })));
                }
            }
        }
        BindingTab::Mouse => {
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
        }
        BindingTab::Gamepad => {
            for &output in Button::ALL.iter().filter(|button| button.virtual_target()) {
                model.button(
                    &format!("layout.binding.pad.{output:?}"),
                    button_name(output),
                    Action::Binding(button, Some(Binding::GamepadButton { button: output })),
                );
            }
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
        &[Insert, Home, PageUp, Delete, End, PageDown, Menu],
        &[Up],
        &[Left, Down, Right],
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

fn layer_name(fn_layer: bool) -> &'static str {
    if fn_layer {
        "Fn 层"
    } else {
        "基础层"
    }
}
