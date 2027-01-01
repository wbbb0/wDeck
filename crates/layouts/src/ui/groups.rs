use super::{
    editor::layer_name,
    views::{binding_name, stick_name, stick_value},
    *,
};
use wdeck_protocol::Emphasis;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GroupSource {
    Buttons(Button, BindingTab),
    Stick(bool),
}

impl GroupSource {
    pub(super) fn back(self) -> View {
        match self {
            Self::Buttons(button, tab) => View::Group(button, tab),
            Self::Stick(right) => View::Stick(right),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BindingSource {
    Button(Button),
    Direction(GroupSource, Direction),
}

impl BindingSource {
    pub(super) fn button(self) -> Option<Button> {
        match self {
            Self::Button(button) => Some(button),
            Self::Direction(GroupSource::Buttons(source, _), direction) => {
                ButtonGroup::of(source).map(|group| group.buttons()[direction.index()])
            }
            Self::Direction(GroupSource::Stick(_), _) => None,
        }
    }

    pub(super) fn back(self) -> View {
        match self {
            Self::Button(_) => View::Editor,
            Self::Direction(group, direction) => View::Custom(group, Some(direction)),
        }
    }

    pub(super) fn title(self, layouts: &Layouts) -> String {
        match self {
            Self::Direction(GroupSource::Stick(right), direction) => {
                format!("{}{}", stick_title(right), direction.title())
            }
            _ => self
                .button()
                .map(|button| layouts.device_button_name(button))
                .unwrap_or_default()
                .into(),
        }
    }

    pub(super) fn binding(self, layouts: &Layouts, preset: &Preset, fn_layer: bool) -> Binding {
        match self {
            Self::Direction(GroupSource::Stick(right), direction) => {
                preset.directions_for_layer(usize::from(right), fn_layer)[direction.index()].clone()
            }
            _ => self.button().map_or(Binding::Disabled, |button| {
                layouts.button_binding(preset, button, fn_layer)
            }),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ButtonGroup {
    Dpad,
    Face,
}

impl ButtonGroup {
    pub(super) fn of(button: Button) -> Option<Self> {
        [Self::Dpad, Self::Face]
            .into_iter()
            .find(|group| group.buttons().contains(&button))
    }

    fn buttons(self) -> [Button; 4] {
        match self {
            Self::Dpad => [Button::Up, Button::Right, Button::Down, Button::Left],
            Self::Face => [Button::North, Button::East, Button::South, Button::West],
        }
    }

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Dpad => "十字键",
            Self::Face => "ABXY",
        }
    }

    fn schemes(self, xbox: bool) -> impl Iterator<Item = ButtonScheme> {
        [
            ButtonScheme::Xbox,
            ButtonScheme::Arrows,
            ButtonScheme::Scroll,
            ButtonScheme::Pointer,
            ButtonScheme::Disabled,
        ]
        .into_iter()
        .filter(move |&scheme| match scheme {
            ButtonScheme::Pointer => matches!(self, Self::Dpad),
            ButtonScheme::Xbox => xbox,
            _ => true,
        })
    }

    fn active<'a>(
        self,
        layouts: &'a Layouts,
        preset: &'a Preset,
    ) -> impl Iterator<Item = (Direction, Button)> + 'a {
        Direction::ALL
            .into_iter()
            .zip(self.buttons())
            .filter(|&(_, button)| {
                layouts.has_editable_button(button) && preset.fn_button != Some(button)
            })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ButtonScheme {
    Xbox,
    Arrows,
    Scroll,
    Pointer,
    Disabled,
}

impl ButtonScheme {
    fn key(self) -> &'static str {
        match self {
            Self::Xbox => "xbox",
            Self::Arrows => "arrows",
            Self::Scroll => "scroll",
            Self::Pointer => "pointer",
            Self::Disabled => "disable",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Xbox => "Xbox 原样",
            Self::Arrows => "方向键",
            Self::Scroll => "滚轮",
            Self::Pointer => "移动鼠标",
            Self::Disabled => "禁用",
        }
    }

    fn group_binding(self, direction: Direction, button: Button) -> Binding {
        if self == Self::Xbox && button.xbox_target().is_some() {
            Binding::GamepadButton { button }
        } else {
            self.binding(direction)
        }
    }

    fn binding(self, direction: Direction) -> Binding {
        match self {
            Self::Xbox => Binding::Disabled,
            Self::Arrows => Binding::Key {
                key: match direction {
                    Direction::Up => Key::Up,
                    Direction::Right => Key::Right,
                    Direction::Down => Key::Down,
                    Direction::Left => Key::Left,
                },
            },
            Self::Scroll => {
                let (horizontal, vertical) = match direction {
                    Direction::Up => (0, -1),
                    Direction::Right => (1, 0),
                    Direction::Down => (0, 1),
                    Direction::Left => (-1, 0),
                };
                Binding::Scroll {
                    horizontal,
                    vertical,
                }
            }
            Self::Pointer => Binding::Pointer,
            Self::Disabled => Binding::Disabled,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum StickOutput {
    Mode(StickMode),
    Arrows,
    Custom,
}

impl StickOutput {
    pub(super) fn current(preset: &Preset, right: bool, fn_layer: bool) -> Self {
        let index = usize::from(right);
        let mode = preset.stick_for_layer(index, fn_layer).mode;
        if mode != StickMode::Directions {
            return Self::Mode(mode);
        }
        if Direction::ALL.into_iter().all(|direction| {
            preset.directions_for_layer(index, fn_layer)[direction.index()]
                == ButtonScheme::Arrows.binding(direction)
        }) {
            Self::Arrows
        } else {
            Self::Custom
        }
    }

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Mode(mode) => stick_name(mode),
            Self::Arrows => ButtonScheme::Arrows.title(),
            Self::Custom => "自定义",
        }
    }
}

impl Layouts {
    pub(super) fn change_binding(
        &mut self,
        source: BindingSource,
        binding: Option<Binding>,
    ) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.effective()?;
        if let Some(button) = source.button() {
            if !self.has_editable_button(button) || effective.fn_button == Some(button) {
                return Err(LayoutError::Changed);
            }
            let mut pointers = Vec::new();
            if draft.target != EditTarget::Shortcuts
                && effective.binding_for_layer(button, draft.fn_layer) == Binding::Pointer
            {
                let inherited = if draft.fn_layer {
                    &effective
                } else {
                    &draft.lower
                };
                let result = binding.clone().unwrap_or_else(|| inherited.binding(button));
                if result != Binding::Pointer {
                    if let View::Binding(_, tab) = self.view {
                        self.view = View::ConfirmPointerEdit(source, tab, binding);
                        return Ok(());
                    }
                    pointers = self.pointer_buttons(&effective, draft.fn_layer);
                }
            }
            self.change_patch(|patch, _, lower, fn_layer| {
                for pointer in pointers.into_iter().filter(|&pointer| pointer != button) {
                    set_binding(patch, lower, fn_layer, pointer, Some(Binding::Disabled));
                }
                if fn_layer {
                    // An explicit base-layer choice must also mask shortcuts
                    // that may move to this key in a later global edit.
                    patch.fn_bindings.insert(button, binding);
                } else {
                    set_binding(patch, lower, false, button, binding);
                }
            })?;
        } else if let BindingSource::Direction(GroupSource::Stick(right), direction) = source {
            self.change_patch(|patch, effective, lower, fn_layer| {
                if fn_layer && binding.is_some() && fn_stick(effective, right).is_none() {
                    set_stick(
                        patch,
                        right,
                        true,
                        effective.stick_for_layer(usize::from(right), true),
                    );
                }
                set_direction(patch, lower, right, fn_layer, direction, binding);
            })?;
        } else {
            return Err(LayoutError::Changed);
        }
        self.view = source.back();
        Ok(())
    }

    pub(super) fn change_button_scheme(
        &mut self,
        source: Button,
        scheme: ButtonScheme,
    ) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.effective()?;
        let group = ButtonGroup::of(source).ok_or(LayoutError::Changed)?;
        if !effective.mode.game_mappings()
            || !group
                .schemes(effective.mode == OutputMode::MappedXbox)
                .any(|available| available == scheme)
        {
            return Err(LayoutError::InvalidBinding);
        }
        let active: Vec<_> = group.active(self, &effective).collect();
        self.change_patch(|patch, _, lower, fn_layer| {
            for (direction, button) in active {
                set_binding(
                    patch,
                    lower,
                    fn_layer,
                    button,
                    Some(scheme.group_binding(direction, button)),
                );
            }
        })
    }

    pub(super) fn change_stick_output(&mut self, right: bool, output: StickOutput) -> Result<()> {
        if output == StickOutput::Custom {
            return self.enter_custom(GroupSource::Stick(right));
        }
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        if output == StickOutput::Arrows
            && draft.lower.mode == OutputMode::MappedXbox
            && !matches!(self.view, View::ConfirmXboxArrows(_))
            && draft
                .effective()?
                .stick_for_layer(usize::from(right), draft.fn_layer)
                .mode
                == StickMode::Gamepad
        {
            self.view = View::ConfirmXboxArrows(right);
            return Ok(());
        }
        self.change_patch(|patch, effective, lower, fn_layer| {
            let stick = effective.stick_for_layer(usize::from(right), fn_layer);
            match output {
                StickOutput::Mode(mode) => {
                    set_stick(patch, right, fn_layer, change_mode(stick, mode));
                    if mode == StickMode::Gamepad && effective.mode == OutputMode::MappedXbox {
                        let other = StickSide::from_right(!right);
                        let source = StickSide::from_right(right);
                        if effective.stick_for_layer(other.index(), fn_layer).mode
                            == StickMode::Gamepad
                        {
                            let occupied = effective.xbox_stick_for_layer(other, fn_layer).target;
                            let mut policy = effective.xbox_stick_for_layer(source, fn_layer);
                            if occupied == policy.target {
                                policy.target = StickSide::from_right(occupied == StickSide::Left);
                                set_xbox_stick(patch, source, fn_layer, policy);
                            }
                        }
                        avoid_xbox_stick_collision(patch, lower, right, fn_layer);
                    }
                }
                StickOutput::Arrows => {
                    set_stick(
                        patch,
                        right,
                        fn_layer,
                        change_mode(stick, StickMode::Directions),
                    );
                    for direction in Direction::ALL {
                        set_direction(
                            patch,
                            lower,
                            right,
                            fn_layer,
                            direction,
                            Some(ButtonScheme::Arrows.binding(direction)),
                        );
                    }
                }
                StickOutput::Custom => {}
            }
        })?;
        self.view = View::Stick(right);
        Ok(())
    }

    pub(super) fn change_xbox_stick(
        &mut self,
        right: bool,
        target: Option<StickSide>,
    ) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        if draft.lower.mode != OutputMode::MappedXbox {
            return Err(LayoutError::InvalidBinding);
        }
        let source = StickSide::from_right(right);
        self.change_patch(|patch, effective, lower, fn_layer| {
            let mut policy = effective.xbox_stick_for_layer(source, fn_layer);
            if let Some(target) = target {
                policy.target = target;
            } else {
                policy.adjusted = !policy.adjusted;
            }
            set_xbox_stick(patch, source, fn_layer, policy);
            avoid_xbox_stick_collision(patch, lower, right, fn_layer);
        })
    }

    pub(super) fn confirm_xbox_arrows(&self, right: bool) -> Model {
        let mut model = Model::page("layout.group.confirm", "改为方向键？");
        model.page.style = Style::Confirm;
        model.page.cursor = "layout.back".into();
        model.page.note = format!(
            "{}将停止使用连续的 Xbox 摇杆轴，改为四个键盘方向键。",
            stick_title(right)
        );
        model.add(
            Field::new("layout.group.confirm", "继续").confirm(Emphasis::Primary),
            Action::XboxArrows(right),
        );
        model
    }

    pub(super) fn enter_custom(&mut self, group: GroupSource) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.effective()?;
        if !effective.mode.game_mappings() {
            return Err(LayoutError::InvalidBinding);
        }
        let confirmed = matches!(self.view, View::ConfirmCustom(_));
        match group {
            GroupSource::Stick(right) => {
                let stick = effective.stick_for_layer(usize::from(right), draft.fn_layer);
                if !confirmed
                    && matches!(
                        stick.mode,
                        StickMode::Mouse | StickMode::Scroll | StickMode::Gamepad
                    )
                {
                    self.view = View::ConfirmCustom(group);
                    return Ok(());
                }
                if stick.mode != StickMode::Directions {
                    self.change_patch(|patch, _, _, fn_layer| {
                        set_stick(
                            patch,
                            right,
                            fn_layer,
                            change_mode(stick, StickMode::Directions),
                        );
                    })?;
                }
            }
            GroupSource::Buttons(source, _) => {
                let pointers = if matches!(ButtonGroup::of(source), Some(ButtonGroup::Dpad)) {
                    self.pointer_buttons(&effective, draft.fn_layer)
                } else {
                    Vec::new()
                };
                if !confirmed && !pointers.is_empty() {
                    self.view = View::ConfirmCustom(group);
                    return Ok(());
                }
                if !pointers.is_empty() {
                    self.change_patch(|patch, _, lower, fn_layer| {
                        for button in pointers {
                            set_binding(patch, lower, fn_layer, button, Some(Binding::Disabled));
                        }
                    })?;
                }
            }
        }
        self.view = View::Custom(group, None);
        Ok(())
    }

    pub(super) fn button_group_page(&self, source: Button, tab: BindingTab) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.effective()?;
        let group = ButtonGroup::of(source).ok_or(LayoutError::Changed)?;
        let active: Vec<_> = group.active(self, &effective).collect();
        let xbox = effective.mode == OutputMode::MappedXbox;
        let current = group.schemes(xbox).find(|&scheme| {
            !active.is_empty()
                && active.iter().all(|&(direction, button)| {
                    effective.binding_for_layer(button, draft.fn_layer)
                        == scheme.group_binding(direction, button)
                })
        });
        let mut model = Model::menu(
            "layout.group",
            format!("{}整组设置 · {}", group.title(), layer_name(draft.fn_layer)),
        );
        model.page.cursor = format!(
            "layout.group.{}",
            current.map_or("custom", ButtonScheme::key)
        );
        for scheme in group.schemes(xbox) {
            model.add(
                Field::new(format!("layout.group.{}", scheme.key()), scheme.title())
                    .value(if current == Some(scheme) {
                        "当前"
                    } else {
                        ""
                    })
                    .action()
                    .off(active.is_empty()),
                Action::ButtonScheme(source, scheme),
            );
        }
        model.add(
            Field::new("layout.group.custom", "自定义")
                .value(if current.is_none() { "当前" } else { "" })
                .action()
                .off(active.is_empty()),
            Action::Custom(GroupSource::Buttons(source, tab)),
        );
        Ok(model)
    }

    pub(super) fn custom_group_page(
        &self,
        group: GroupSource,
        focus: Option<Direction>,
    ) -> Result<Model> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let effective = draft.effective()?;
        let title = match group {
            GroupSource::Buttons(source, _) => {
                ButtonGroup::of(source).ok_or(LayoutError::Changed)?.title()
            }
            GroupSource::Stick(right) => stick_title(right),
        };
        let mut model = Model::menu(
            "layout.group.custom",
            format!("{title}自定义 · {}", layer_name(draft.fn_layer)),
        );
        for direction in Direction::ALL {
            let source = BindingSource::Direction(group, direction);
            if source.button().is_some_and(|button| {
                !self.has_editable_button(button) || effective.fn_button == Some(button)
            }) {
                continue;
            }
            let key = format!("layout.group.direction.{direction:?}");
            if focus == Some(direction) {
                model.page.cursor.clone_from(&key);
            }
            model.add(
                Field::new(key, source.title(self))
                    .value(self.describe(&source.binding(self, &effective, draft.fn_layer)))
                    .action(),
                Action::Open(View::Binding(
                    source,
                    if effective.mode == OutputMode::MappedXbox {
                        BindingTab::Gamepad
                    } else {
                        BindingTab::MainKeys
                    },
                )),
            );
        }
        Ok(model)
    }

    pub(super) fn confirm_custom_page(&self, group: GroupSource) -> Result<Model> {
        let mut model = Model::page("layout.group.confirm", "切换为自定义");
        model.page.style = Style::Confirm;
        model.page.cursor = "layout.back".into();
        model.page.note = match group {
            GroupSource::Stick(_) => "继续将停止原有的连续轴输出，随后可分别设置四个方向。",
            GroupSource::Buttons(..) => "鼠标移动只支持整组设置。继续会禁用仍用于鼠标移动的方向。",
        }
        .into();
        model.add(
            Field::new("layout.group.confirm", "继续").confirm(Emphasis::Primary),
            Action::Custom(group),
        );
        Ok(model)
    }

    pub(super) fn confirm_pointer_page(
        &self,
        source: BindingSource,
        binding: Option<Binding>,
    ) -> Model {
        let mut model = Model::page(
            "layout.group.confirm",
            format!("更改{}的绑定", source.title(self)),
        );
        model.page.style = Style::Confirm;
        model.page.cursor = "layout.back".into();
        model.page.note = "鼠标移动只支持整组设置。继续会禁用其他仍用于鼠标移动的方向。".into();
        model.add(
            Field::new("layout.group.confirm", "继续").confirm(Emphasis::Primary),
            Action::Binding(source, binding),
        );
        model
    }

    fn pointer_buttons(&self, preset: &Preset, fn_layer: bool) -> Vec<Button> {
        ButtonGroup::Dpad
            .active(self, preset)
            .filter(|&(_, button)| preset.binding_for_layer(button, fn_layer) == Binding::Pointer)
            .map(|(_, button)| button)
            .collect()
    }
}

pub(super) fn avoid_xbox_stick_collision(
    patch: &mut LayoutPatch,
    lower: &Preset,
    right: bool,
    fn_layer: bool,
) {
    if lower.mode != OutputMode::MappedXbox {
        return;
    }
    let source = StickSide::from_right(right);
    let other = StickSide::from_right(!right);
    for layer in [false, true]
        .into_iter()
        .filter(|layer| *layer || !fn_layer)
    {
        let Ok(candidate) = patch.preview(lower.clone()) else {
            return;
        };
        if [source, other]
            .into_iter()
            .any(|side| candidate.stick_for_layer(side.index(), layer).mode != StickMode::Gamepad)
        {
            continue;
        }
        let target = candidate.xbox_stick_for_layer(source, layer).target;
        let mut sibling = candidate.xbox_stick_for_layer(other, layer);
        if sibling.target == target {
            sibling.target = StickSide::from_right(target == StickSide::Left);
            set_xbox_stick(patch, other, layer, sibling);
        }
    }
}

fn set_xbox_stick(patch: &mut LayoutPatch, source: StickSide, fn_layer: bool, policy: XboxStick) {
    match (source, fn_layer) {
        (StickSide::Left, false) => patch.xbox_left = Some(policy),
        (StickSide::Right, false) => patch.xbox_right = Some(policy),
        (StickSide::Left, true) => patch.fn_xbox_left = Some(Some(policy)),
        (StickSide::Right, true) => patch.fn_xbox_right = Some(Some(policy)),
    }
}

pub(super) fn stick_title(right: bool) -> &'static str {
    if right {
        "右摇杆"
    } else {
        "左摇杆"
    }
}

pub(super) fn stick_layer_value(preset: &Preset, right: bool, fn_layer: bool) -> String {
    let index = usize::from(right);
    let stick = preset.stick_for_layer(index, fn_layer);
    match StickOutput::current(preset, right, fn_layer) {
        StickOutput::Mode(StickMode::Gamepad) if preset.mode == OutputMode::MappedXbox => {
            let policy = preset.xbox_stick_for_layer(StickSide::from_right(right), fn_layer);
            let quality = if policy.adjusted {
                "使用轴参数"
            } else {
                "原样"
            };
            format!(
                "Xbox {} · {quality}",
                stick_title(policy.target == StickSide::Right)
            )
        }
        StickOutput::Mode(_) => stick_value(stick),
        StickOutput::Arrows => ButtonScheme::Arrows.title().into(),
        StickOutput::Custom => Direction::ALL
            .into_iter()
            .map(|direction| {
                format!(
                    "{} {}",
                    direction.title(),
                    binding_name(&preset.directions_for_layer(index, fn_layer)[direction.index()])
                )
            })
            .collect::<Vec<_>>()
            .join(" · "),
    }
}

impl Direction {
    fn title(self) -> &'static str {
        match self {
            Self::Up => "上",
            Self::Right => "右",
            Self::Down => "下",
            Self::Left => "左",
        }
    }
}

fn change_mode(mut stick: StickConfig, mode: StickMode) -> StickConfig {
    if stick.mode != mode {
        let original = stick;
        let old_default = StickConfig::for_mode(stick.mode);
        let new_default = StickConfig::for_mode(mode);
        if stick.deadzone == old_default.deadzone {
            stick.deadzone = new_default.deadzone;
        }
        if stick.hysteresis == old_default.hysteresis {
            stick.hysteresis = new_default.hysteresis;
        }
        if stick.deadzone + stick.hysteresis >= 1.0 {
            stick.deadzone = original.deadzone;
            stick.hysteresis = original.hysteresis;
        }
        if stick.exponent == old_default.exponent {
            stick.exponent = new_default.exponent;
        }
        if stick.speed == old_default.speed
            || stick.mode == StickMode::Scroll
            || mode == StickMode::Scroll
        {
            stick.speed = new_default.speed;
        }
        stick.mode = mode;
    }
    stick
}

pub(super) fn direction_patch(
    patch: &mut LayoutPatch,
    right: bool,
) -> &mut BTreeMap<Direction, Binding> {
    if right {
        &mut patch.right_directions
    } else {
        &mut patch.left_directions
    }
}

pub(super) fn fn_direction_patch(
    patch: &mut LayoutPatch,
    right: bool,
) -> &mut Option<Option<BTreeMap<Direction, Option<Binding>>>> {
    if right {
        &mut patch.fn_right_directions
    } else {
        &mut patch.fn_left_directions
    }
}

fn set_direction(
    patch: &mut LayoutPatch,
    lower: &Preset,
    right: bool,
    fn_layer: bool,
    direction: Direction,
    binding: Option<Binding>,
) {
    if !fn_layer {
        let directions = direction_patch(patch, right);
        if let Some(binding) = binding {
            directions.insert(direction, binding);
        } else {
            directions.remove(&direction);
        }
        return;
    }
    let overlay = fn_direction_patch(patch, right);
    if matches!(overlay, Some(None)) {
        if binding.is_none() {
            return;
        }
        *overlay = Some(Some(
            Direction::ALL
                .into_iter()
                .map(|direction| (direction, None))
                .collect(),
        ));
    }
    let index = usize::from(right);
    let has_parent_override = lower.fn_stick_directions[index].is_some()
        && !lower.fn_stick_direction_inherit[index][direction.index()];
    if binding.is_some() || has_parent_override {
        let directions = overlay
            .get_or_insert_with(|| Some(BTreeMap::new()))
            .as_mut()
            .unwrap();
        directions.insert(direction, binding);
    } else if let Some(Some(directions)) = overlay {
        directions.remove(&direction);
        if directions.is_empty() {
            *overlay = None;
        }
    }
}
