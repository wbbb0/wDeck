use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, error::Error, fmt};

macro_rules! choices {
    ($name:ident { $($variant:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }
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
    pub const fn reserved(self) -> bool {
        matches!(self, Self::Home | Self::QuickAccess)
    }

    pub const fn virtual_target(self) -> bool {
        !matches!(
            self,
            Self::Home | Self::QuickAccess | Self::Share | Self::Dots | Self::Extra
        )
    }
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
    Native,
    Gamepad
});
choices!(StickMode {
    Disabled,
    Mouse,
    Scroll,
    Gamepad
});

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Binding {
    Disabled,
    Key { key: Key },
    Chord { keys: Vec<Key> },
    MouseButton { button: MouseButton },
    Scroll { horizontal: i8, vertical: i8 },
    GamepadButton { button: Button },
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
            deadzone: if mode == StickMode::Gamepad {
                0.06
            } else {
                0.14
            },
            hysteresis: 0.04,
            speed: match mode {
                StickMode::Mouse => 1000.0,
                StickMode::Scroll => 24.0,
                StickMode::Gamepad | StickMode::Disabled => 800.0,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fn_button: Option<Button>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fn_bindings: BTreeMap<Button, Binding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fn_left_stick: Option<StickConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fn_right_stick: Option<StickConfig>,
}

impl Default for Preset {
    fn default() -> Self {
        Self::desktop()
    }
}

impl Preset {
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
            fn_button: None,
            fn_bindings: BTreeMap::new(),
            fn_left_stick: None,
            fn_right_stick: None,
        }
    }

    pub fn native() -> Self {
        Self {
            mode: OutputMode::Native,
            ..Self::gamepad()
        }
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
        if button.reserved() {
            return Binding::Disabled;
        }
        if let Some(binding) = self.bindings.get(&button) {
            return binding.clone();
        }
        if self.mode != OutputMode::KeyboardMouse {
            return if button.virtual_target() {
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

    /// Resolves an editor layer regardless of whether it has a runtime modifier source.
    pub fn binding_for_layer(&self, button: Button, fn_layer: bool) -> Binding {
        if fn_layer && !button.reserved() {
            if let Some(binding) = self.fn_bindings.get(&button) {
                return binding.clone();
            }
        }
        self.binding(button)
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

    pub fn validate(&self) -> Result<(), PresetError> {
        if self.mode == OutputMode::Native {
            return if *self == Self::native() {
                Ok(())
            } else {
                Err(PresetError("native controller mappings are fixed".into()))
            };
        }
        if self.mode != OutputMode::KeyboardMouse
            && (self.fn_button.is_some()
                || !self.fn_bindings.is_empty()
                || self.fn_left_stick.is_some()
                || self.fn_right_stick.is_some())
        {
            return Err(PresetError("Fn requires keyboard and mouse output".into()));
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
            if stick.mode != StickMode::Disabled
                && (stick.mode == StickMode::Gamepad) != (self.mode == OutputMode::Gamepad)
            {
                return Err(PresetError(format!(
                    "{name} cannot use a separate output path"
                )));
            }
        }
        let TriggerConfig { press, release } = self.triggers;
        if !(0.0..1.0).contains(&release) || !(0.0..=1.0).contains(&press) || press <= release {
            return Err(PresetError("invalid trigger hysteresis".into()));
        }
        for (button, binding) in self.bindings.iter().chain(&self.fn_bindings) {
            if button.reserved() {
                return Err(PresetError(format!("{button:?} is reserved")));
            }
            match binding {
                Binding::Disabled => (),
                Binding::GamepadButton { button }
                    if self.mode == OutputMode::Gamepad && button.virtual_target() => {}
                Binding::Key { .. } | Binding::MouseButton { .. }
                    if self.mode == OutputMode::KeyboardMouse => {}
                Binding::Chord { keys }
                    if self.mode == OutputMode::KeyboardMouse
                        && (2..=Self::MAX_CHORD_KEYS).contains(&keys.len())
                        && keys
                            .iter()
                            .enumerate()
                            .all(|(i, key)| !keys[..i].contains(key)) => {}
                Binding::Scroll {
                    horizontal,
                    vertical,
                } if self.mode == OutputMode::KeyboardMouse
                    && (-32..=32).contains(horizontal)
                    && (-32..=32).contains(vertical)
                    && (*horizontal != 0 || *vertical != 0) => {}
                _ => return Err(PresetError(format!("invalid binding for {button:?}"))),
            }
        }
        Ok(())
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
