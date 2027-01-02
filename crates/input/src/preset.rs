use serde::{Deserialize, Serialize};
use std::{borrow::Cow, collections::BTreeMap, error::Error, fmt};

macro_rules! choices {
    ($name:ident { $($variant:ident),+ $(,)? } $($runtime:tt)*) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant,)+ $($runtime)* }
        impl $name { pub const ALL: &'static [Self] = &[$(Self::$variant),+]; }
    };
}

choices!(Button {
    South,
    East,
    West,
    North,
    LeftShoulder,
    RightShoulder,
    LeftTrigger,
    RightTrigger,
    LeftStick,
    RightStick,
    Up,
    Down,
    Left,
    Right,
    Start,
    Select,
    BackLeft,
    BackRight,
    Home,
    QuickAccess,
    Share,
    Dots,
    Extra,
});

impl Button {
    /// Digital second keys shared by UI, desktop and both controller modes.
    /// The layout also excludes its own modifier and unavailable chassis keys.
    pub const fn shortcut_key(self) -> bool {
        !self.reserved()
            && !matches!(
                self,
                Self::BackLeft | Self::LeftTrigger | Self::RightTrigger
            )
    }

    pub const fn reserved(self) -> bool {
        matches!(self, Self::Home | Self::QuickAccess)
    }

    pub const fn virtual_target(self) -> bool {
        !matches!(
            self,
            Self::Home | Self::QuickAccess | Self::Share | Self::Dots | Self::Extra
        )
    }

    pub fn xbox_target(self) -> Option<XboxTarget> {
        if let Some(index) = self.dpad_index() {
            return Some(XboxTarget::Hat(index));
        }
        match self {
            Self::LeftTrigger => Some(XboxTarget::Trigger(Axis::LeftTrigger)),
            Self::RightTrigger => Some(XboxTarget::Trigger(Axis::RightTrigger)),
            _ => XBOX_KEYS
                .iter()
                .find(|&&(button, _)| button == self)
                .map(|&(_, code)| XboxTarget::Key(code)),
        }
    }

    pub(crate) const fn dpad_index(self) -> Option<usize> {
        Some(match self {
            Self::Up => 0,
            Self::Right => 1,
            Self::Down => 2,
            Self::Left => 3,
            _ => return None,
        })
    }
}

pub(crate) const XBOX_KEYS: [(Button, u16); 10] = [
    (Button::South, 0x130),
    (Button::East, 0x131),
    (Button::West, 0x133),
    (Button::North, 0x134),
    (Button::LeftShoulder, 0x136),
    (Button::RightShoulder, 0x137),
    (Button::Select, 0x13a),
    (Button::Start, 0x13b),
    (Button::LeftStick, 0x13d),
    (Button::RightStick, 0x13e),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum XboxTarget {
    Key(u16),
    Hat(usize),
    Trigger(Axis),
}

choices!(Axis {
    LeftX,
    LeftY,
    RightX,
    RightY,
    LeftTrigger,
    RightTrigger
});

impl Axis {
    pub(crate) const fn index(self) -> usize {
        self as usize
    }
    pub const fn trigger(self) -> bool {
        matches!(self, Self::LeftTrigger | Self::RightTrigger)
    }
}

choices!(Key {
    Enter,
    Escape,
    Space,
    Menu,
    Backspace,
    Tab,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    Shift,
    Control,
    Alt,
    Super,
    RightShift,
    RightControl,
    RightAlt,
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Num0,
    Num1,
    Num2,
    Num3,
    Num4,
    Num5,
    Num6,
    Num7,
    Num8,
    Num9,
    Minus,
    Equal,
    LeftBracket,
    RightBracket,
    Backslash,
    Semicolon,
    Apostrophe,
    Grave,
    Comma,
    Period,
    Slash,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
});

choices!(MouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward
});
choices!(OutputMode {
    KeyboardMouse,
    Gamepad,
    MappedXbox,
});

impl OutputMode {
    pub const fn private_gamepad(self) -> bool {
        matches!(self, Self::MappedXbox)
    }

    pub const fn game_mappings(self) -> bool {
        matches!(self, Self::KeyboardMouse | Self::MappedXbox)
    }
}

choices!(StickSide { Left, Right });

impl StickSide {
    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn from_right(right: bool) -> Self {
        if right {
            Self::Right
        } else {
            Self::Left
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct XboxStick {
    pub target: StickSide,
    pub adjusted: bool,
}

impl XboxStick {
    pub const fn direct(source: StickSide) -> Self {
        Self {
            target: source,
            adjusted: false,
        }
    }
}
choices!(StickMode {
    Disabled,
    Mouse,
    Scroll,
    Gamepad,
    Directions,
});

choices!(SystemAction {
    VolumeUp,
    VolumeDown,
    Mute,
    BrightnessUp,
    BrightnessDown,
    DoNotDisturb,
    Home,
    Previous,
    Switcher,
    Sidebar,
    PowerMenu,
    ToggleKeyboard,
    Screenshot,
    RemoteInput,
}
    /// Worker-local reference into the current session's application table.
    #[serde(skip)]
    SwitchApplication { version: u64, index: u16 },
);

impl SystemAction {
    pub(crate) const fn repeats(self) -> bool {
        matches!(
            self,
            Self::VolumeUp | Self::VolumeDown | Self::BrightnessUp | Self::BrightnessDown
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Binding {
    Disabled,
    Key { key: Key },
    Chord { keys: Vec<Key> },
    MouseButton { button: MouseButton },
    Scroll { horizontal: i8, vertical: i8 },
    GamepadButton { button: Button },
    System { action: SystemAction },
    SwitchApplication { id: String },
    Pointer,
}

/// Desktop discovery flattens subdirectories with '-' and caps IDs at 240 bytes.
/// Session checks the catalog and task identity before acting on an ID.
pub fn valid_application_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 240 && !id.contains('/') && !id.chars().any(char::is_control)
}

impl Binding {
    pub(crate) fn shortcut(&self) -> bool {
        matches!(
            self,
            Self::SwitchApplication { .. }
                | Self::System {
                    action: SystemAction::ToggleKeyboard
                        | SystemAction::RemoteInput
                        | SystemAction::SwitchApplication { .. }
                }
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct StickConfig {
    pub mode: StickMode,
    pub deadzone: f32,
    pub hysteresis: f32,
    pub speed: f32,
    pub exponent: f32,
    pub invert_y: bool,
}

impl Default for StickConfig {
    fn default() -> Self {
        Self::for_mode(StickMode::Mouse)
    }
}

impl StickConfig {
    pub fn for_mode(mode: StickMode) -> Self {
        Self {
            mode,
            deadzone: match mode {
                StickMode::Gamepad => 0.06,
                StickMode::Directions => 0.35,
                _ => 0.14,
            },
            hysteresis: if mode == StickMode::Directions {
                0.12
            } else {
                0.04
            },
            speed: match mode {
                StickMode::Mouse => 1000.0,
                StickMode::Scroll => 24.0,
                StickMode::Gamepad | StickMode::Directions | StickMode::Disabled => 800.0,
            },
            exponent: if mode == StickMode::Gamepad { 1.0 } else { 1.6 },
            invert_y: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct TriggerConfig {
    pub press: f32,
    pub release: f32,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            press: 0.55,
            release: 0.35,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Preset {
    pub mode: OutputMode,
    pub bindings: BTreeMap<Button, Binding>,
    pub left_stick: StickConfig,
    pub right_stick: StickConfig,
    pub triggers: TriggerConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fn_button: Option<Button>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fn_bindings: BTreeMap<Button, Binding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fn_left_stick: Option<StickConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fn_right_stick: Option<StickConfig>,
    /// Digital stick sources ordered up, right, down, left. Left stick first.
    #[serde(skip_serializing_if = "disabled_stick_directions")]
    pub stick_directions: [[Binding; 4]; 2],
    #[serde(skip_serializing_if = "no_fn_stick_directions")]
    pub fn_stick_directions: [Option<[Binding; 4]>; 2],
    /// Marks slots already resolved from the base directions during layout composition.
    #[serde(skip_serializing_if = "no_inherited_stick_directions")]
    pub fn_stick_direction_inherit: [[bool; 4]; 2],
    #[serde(skip_serializing_if = "no_xbox_sticks")]
    pub xbox_sticks: [Option<XboxStick>; 2],
    #[serde(skip_serializing_if = "no_xbox_sticks")]
    pub fn_xbox_sticks: [Option<XboxStick>; 2],
}

fn no_xbox_sticks(sticks: &[Option<XboxStick>; 2]) -> bool {
    sticks.iter().all(Option::is_none)
}

fn disabled_stick_directions(directions: &[[Binding; 4]; 2]) -> bool {
    directions
        .iter()
        .flatten()
        .all(|binding| *binding == Binding::Disabled)
}

fn no_fn_stick_directions(directions: &[Option<[Binding; 4]>; 2]) -> bool {
    directions.iter().all(Option::is_none)
}

fn no_inherited_stick_directions(inherit: &[[bool; 4]; 2]) -> bool {
    !inherit.iter().flatten().any(|&inherits| inherits)
}

impl Default for Preset {
    fn default() -> Self {
        Self::desktop()
    }
}

impl Preset {
    /// Explicit Disabled is an assignment too. A disabled Fn still reserves
    /// its configured physical source for conflict and editor diagnostics.
    pub fn direction_conflict(&self) -> bool {
        self.bindings.contains_key(&Button::BackRight)
            || self.fn_bindings.contains_key(&Button::BackRight)
            || self
                .fn_button
                .is_some_and(|button| button == Button::BackRight || button.dpad_index().is_some())
    }

    pub const DEADZONE_RANGE: std::ops::RangeInclusive<f32> = 0.0..=0.8;
    pub const HYSTERESIS_RANGE: std::ops::RangeInclusive<f32> = 0.0..=0.2;
    pub const MOUSE_SPEED_RANGE: std::ops::RangeInclusive<f32> = 1.0..=4000.0;
    pub const SCROLL_SPEED_RANGE: std::ops::RangeInclusive<f32> = 1.0..=60.0;
    pub const EXPONENT_RANGE: std::ops::RangeInclusive<f32> = 0.25..=5.0;
    pub const MAX_CHORD_KEYS: usize = 8;

    pub fn desktop() -> Self {
        Self {
            mode: OutputMode::KeyboardMouse,
            bindings: BTreeMap::new(),
            left_stick: StickConfig::default(),
            right_stick: StickConfig::default(),
            triggers: TriggerConfig::default(),
            fn_button: Some(Button::BackLeft),
            fn_bindings: BTreeMap::new(),
            fn_left_stick: None,
            fn_right_stick: None,
            stick_directions: std::array::from_fn(|_| std::array::from_fn(|_| Binding::Disabled)),
            fn_stick_directions: [None, None],
            fn_stick_direction_inherit: [[false; 4]; 2],
            xbox_sticks: [None; 2],
            fn_xbox_sticks: [None; 2],
        }
    }

    /// UI navigation always uses the chassis modifier. Only explicit Fn
    /// shortcuts cross over from the default layout, never its outputs.
    pub fn into_ui_shortcuts(self) -> Self {
        let mut ui = Self::desktop();
        if self.fn_button.is_some() {
            ui.fn_bindings = self.fn_bindings;
            ui.fn_bindings
                .retain(|key, binding| key.shortcut_key() && binding.shortcut());
        }
        ui
    }

    pub fn mapped_xbox() -> Self {
        Self {
            mode: OutputMode::MappedXbox,
            ..Self::gamepad()
        }
    }

    /// The base Xbox controls retain their original positions and axis values.
    /// Extra chassis buttons and shortcuts do not change this description.
    pub fn xbox_identity(&self) -> bool {
        self.mode == OutputMode::MappedXbox
            && Button::ALL
                .iter()
                .copied()
                .filter(|b| b.xbox_target().is_some())
                .all(|button| {
                    self.fn_button != Some(button)
                        && *self.resolved_binding(button, false)
                            == Binding::GamepadButton { button }
                })
            && StickSide::ALL
                .iter()
                .all(|&side| self.raw_xbox_stick_target(side) == Some(side))
    }

    pub(crate) fn raw_xbox_stick_target(&self, side: StickSide) -> Option<StickSide> {
        let policy = self.xbox_stick_for_layer(side, false);
        (self.stick_for_layer(side.index(), false).mode == StickMode::Gamepad && !policy.adjusted)
            .then_some(policy.target)
    }

    pub fn xbox_stick_for_layer(&self, source: StickSide, fn_layer: bool) -> XboxStick {
        let index = source.index();
        fn_layer
            .then_some(self.fn_xbox_sticks[index])
            .flatten()
            .or(self.xbox_sticks[index])
            .unwrap_or_else(|| XboxStick::direct(source))
    }

    pub fn gamepad() -> Self {
        let stick = StickConfig::for_mode(StickMode::Gamepad);
        Self {
            mode: OutputMode::Gamepad,
            left_stick: stick,
            right_stick: stick,
            ..Self::desktop()
        }
    }

    pub fn binding(&self, button: Button) -> Binding {
        self.binding_for_layer(button, false)
    }

    /// Resolves an editor layer regardless of whether it has a runtime modifier source.
    pub fn binding_for_layer(&self, button: Button, fn_layer: bool) -> Binding {
        self.resolved_binding(button, fn_layer).into_owned()
    }

    // The engine copies keys into its fixed-size action directly from the preset.
    // Only implicit defaults need a temporary value.
    pub(crate) fn resolved_binding(&self, button: Button, fn_layer: bool) -> Cow<'_, Binding> {
        if button.reserved() {
            return Cow::Borrowed(&Binding::Disabled);
        }
        if fn_layer {
            if let Some(binding) = self.fn_bindings.get(&button) {
                return Cow::Borrowed(binding);
            }
        }
        if let Some(binding) = self.bindings.get(&button) {
            return Cow::Borrowed(binding);
        }
        Cow::Owned(self.default_binding(button))
    }

    fn default_binding(&self, button: Button) -> Binding {
        if self.mode != OutputMode::KeyboardMouse {
            let available = if self.mode == OutputMode::MappedXbox {
                button.xbox_target().is_some()
            } else {
                button.virtual_target()
            };
            return if available {
                Binding::GamepadButton { button }
            } else {
                Binding::Disabled
            };
        }
        match button {
            Button::LeftShoulder
            | Button::RightShoulder
            | Button::LeftStick
            | Button::RightStick => Binding::MouseButton {
                button: MouseButton::Left,
            },
            Button::LeftTrigger | Button::RightTrigger => Binding::MouseButton {
                button: MouseButton::Right,
            },
            Button::South => Binding::Key { key: Key::Enter },
            Button::East => Binding::Key { key: Key::Escape },
            Button::West => Binding::Key { key: Key::PageDown },
            Button::North => Binding::Key { key: Key::PageUp },
            Button::Up => Binding::Key { key: Key::Up },
            Button::Down => Binding::Key { key: Key::Down },
            Button::Left => Binding::Key { key: Key::Left },
            Button::Right => Binding::Key { key: Key::Right },
            _ => Binding::Disabled,
        }
    }

    pub fn stick_for_layer(&self, index: usize, fn_layer: bool) -> StickConfig {
        let (base, overlay) = if index == 0 {
            (self.left_stick, self.fn_left_stick)
        } else {
            (self.right_stick, self.fn_right_stick)
        };
        if fn_layer {
            overlay.unwrap_or(base)
        } else {
            base
        }
    }

    pub fn directions_for_layer(&self, index: usize, fn_layer: bool) -> &[Binding; 4] {
        if fn_layer {
            if let Some(directions) = &self.fn_stick_directions[index] {
                return directions;
            }
        }
        &self.stick_directions[index]
    }

    fn binding_slots(&mut self) -> impl Iterator<Item = &mut Binding> {
        self.bindings
            .values_mut()
            .chain(self.fn_bindings.values_mut())
            .chain(self.stick_directions.iter_mut().flatten())
            .chain(self.fn_stick_directions.iter_mut().flatten().flatten())
    }

    /// Compile an effective layout once, before handing it to the worker.
    /// An index from a previous layout cannot be reinterpreted in this table.
    pub fn compile_applications(&mut self, version: u64) -> Result<Vec<String>, PresetError> {
        self.validate()?;
        if self.binding_slots().any(|binding| {
            matches!(
                binding,
                Binding::System {
                    action: SystemAction::SwitchApplication { .. }
                }
            )
        }) {
            return Err(PresetError(
                "application binding is already compiled".into(),
            ));
        }
        // Two maps keyed by Button, plus two sticks per layer.
        const _: () = assert!(Button::ALL.len() * 2 + 16 <= u16::MAX as usize);
        let mut ids = Vec::new();
        for binding in self.binding_slots() {
            if let Binding::SwitchApplication { id } = binding {
                let index = ids.iter().position(|known| known == id).unwrap_or_else(|| {
                    ids.push(std::mem::take(id));
                    ids.len() - 1
                });
                *binding = Binding::System {
                    action: SystemAction::SwitchApplication {
                        version,
                        index: index as u16,
                    },
                };
            }
        }
        Ok(ids)
    }

    pub fn validate(&self) -> Result<(), PresetError> {
        if self.mode == OutputMode::Gamepad
            && (!self.safe_gamepad_fn()
                || self.fn_left_stick.is_some()
                || self.fn_right_stick.is_some()
                || !no_fn_stick_directions(&self.fn_stick_directions))
        {
            return Err(PresetError("unsupported gamepad Fn mapping".into()));
        }
        if self.mode == OutputMode::Gamepad && !disabled_stick_directions(&self.stick_directions) {
            return Err(PresetError(
                "digital stick directions require keyboard and mouse output".into(),
            ));
        }
        if let Some(button) = self.fn_button.filter(|button| button.reserved()) {
            return Err(PresetError(format!("{button:?} is reserved")));
        }
        for (name, stick) in [
            ("left_stick", Some(self.left_stick)),
            ("right_stick", Some(self.right_stick)),
            ("fn_left_stick", self.fn_left_stick),
            ("fn_right_stick", self.fn_right_stick),
        ]
        .into_iter()
        .filter_map(|(name, stick)| Some((name, stick?)))
        {
            if !Self::DEADZONE_RANGE.contains(&stick.deadzone)
                || !Self::HYSTERESIS_RANGE.contains(&stick.hysteresis)
                || stick.deadzone + stick.hysteresis >= 1.0
                || !Self::EXPONENT_RANGE.contains(&stick.exponent)
                || !(if stick.mode == StickMode::Scroll {
                    Self::SCROLL_SPEED_RANGE
                } else {
                    Self::MOUSE_SPEED_RANGE
                })
                .contains(&stick.speed)
            {
                return Err(PresetError(format!("invalid {name} calibration")));
            }
            if (self.mode == OutputMode::KeyboardMouse && stick.mode == StickMode::Gamepad)
                || (self.mode == OutputMode::Gamepad
                    && !matches!(stick.mode, StickMode::Gamepad | StickMode::Disabled))
            {
                return Err(PresetError(format!(
                    "{name} cannot use a separate output path"
                )));
            }
        }
        if self.mode == OutputMode::MappedXbox {
            for fn_layer in [false, true] {
                let [left, right] = [StickSide::Left, StickSide::Right].map(|source| {
                    (self.stick_for_layer(source.index(), fn_layer).mode == StickMode::Gamepad)
                        .then(|| self.xbox_stick_for_layer(source, fn_layer).target)
                });
                if left.is_some() && left == right {
                    return Err(PresetError("Xbox stick target is already in use".into()));
                }
            }
        } else if !no_xbox_sticks(&self.xbox_sticks) || !no_xbox_sticks(&self.fn_xbox_sticks) {
            return Err(PresetError(
                "Xbox stick settings require a managed mapped controller".into(),
            ));
        }
        let TriggerConfig { press, release } = self.triggers;
        if !(0.0..1.0).contains(&release) || !(0.0..=1.0).contains(&press) || press <= release {
            return Err(PresetError("invalid trigger hysteresis".into()));
        }
        for (button, binding) in self.bindings.iter().chain(&self.fn_bindings) {
            if button.reserved() {
                return Err(PresetError(format!("{button:?} is reserved")));
            }
            if !self.valid_binding(binding, button.dpad_index().is_some()) {
                return Err(PresetError(format!("invalid binding for {button:?}")));
            }
        }
        for (index, base) in self.stick_directions.iter().enumerate() {
            let overlay = self.fn_stick_directions[index].as_ref();
            for (direction, binding) in base.iter().enumerate() {
                let fn_binding = overlay.map(|directions| &directions[direction]);
                if !self.valid_binding(binding, false)
                    || fn_binding.is_some_and(|binding| !self.valid_binding(binding, false))
                {
                    return Err(PresetError(format!(
                        "invalid binding for stick {index}, direction {direction}"
                    )));
                }
                if self.fn_stick_direction_inherit[index][direction] && fn_binding != Some(binding)
                {
                    return Err(PresetError(format!(
                        "unresolved Fn binding for stick {index}, direction {direction}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn valid_binding(&self, binding: &Binding, dpad: bool) -> bool {
        match (self.mode, binding) {
            (_, Binding::Disabled) => true,
            (_, Binding::SwitchApplication { id }) => valid_application_id(id),
            (
                OutputMode::Gamepad,
                Binding::System {
                    action:
                        SystemAction::ToggleKeyboard
                        | SystemAction::RemoteInput
                        | SystemAction::SwitchApplication { .. },
                },
            ) => true,
            (OutputMode::Gamepad, Binding::GamepadButton { button }) => button.virtual_target(),
            (OutputMode::MappedXbox, Binding::GamepadButton { button }) => {
                button.xbox_target().is_some()
            }
            (
                OutputMode::KeyboardMouse | OutputMode::MappedXbox,
                Binding::Key { .. } | Binding::MouseButton { .. } | Binding::System { .. },
            ) => true,
            (OutputMode::KeyboardMouse | OutputMode::MappedXbox, Binding::Chord { keys }) => {
                (2..=Self::MAX_CHORD_KEYS).contains(&keys.len())
                    && keys
                        .iter()
                        .enumerate()
                        .all(|(i, key)| !keys[..i].contains(key))
            }
            (
                OutputMode::KeyboardMouse | OutputMode::MappedXbox,
                Binding::Scroll {
                    horizontal,
                    vertical,
                },
            ) => {
                (-32..=32).contains(horizontal)
                    && (-32..=32).contains(vertical)
                    && (*horizontal != 0 || *vertical != 0)
            }
            (OutputMode::KeyboardMouse | OutputMode::MappedXbox, Binding::Pointer) => dpad,
            _ => false,
        }
    }

    fn safe_gamepad_fn(&self) -> bool {
        matches!(self.fn_button, None | Some(Button::BackLeft))
            && self.fn_bindings.iter().all(|(button, binding)| {
                button.shortcut_key() && (*binding == Binding::Disabled || binding.shortcut())
            })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PresetError(pub String);

impl fmt::Display for PresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for PresetError {}
