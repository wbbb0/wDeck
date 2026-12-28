//! Session owns leases. This table contains only the validated local input policy.
use crate::{Axis, Button, Key, MouseButton, Navigation};
use std::ops::{BitOr, Sub};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum InputLayer {
    Foreground = 50,
    Multitask = 60,
    Performance = 70,
    Keyboard = 80,
    Sidebar = 90,
}

impl InputLayer {
    pub const ORDER: [Self; 5] = [
        Self::Sidebar,
        Self::Keyboard,
        Self::Performance,
        Self::Multitask,
        Self::Foreground,
    ];

    fn index(self) -> usize {
        Self::ORDER
            .iter()
            .position(|&layer| layer == self)
            .expect("declared layer")
    }
}

const _: () = {
    let mut i = 1;
    while i < InputLayer::ORDER.len() {
        assert!(InputLayer::ORDER[i - 1] as u8 > InputLayer::ORDER[i] as u8);
        i += 1;
    }
    assert!(Button::ALL.len() <= 32);
    assert!(Axis::ALL.len() <= 16);
};

/// Session issues a new nonzero, increasing instance on each grant within a layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputOwner {
    pub layer: InputLayer,
    pub instance: u64,
}

/// Closed set of ordinary capabilities. Reserved actions have no ordinary bit.
/// A stick is one gesture even when X and Y arrive as separate samples.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputMask(u64);

impl InputMask {
    pub const NONE: Self = Self(0);
    pub const ABXY: Self =
        Self::buttons(&[Button::South, Button::East, Button::West, Button::North]);
    pub const DPAD: Self = Self::buttons(&[Button::Up, Button::Right, Button::Down, Button::Left]);
    pub const SHOULDERS: Self = Self::buttons(&[Button::LeftShoulder, Button::RightShoulder]);
    pub const TRIGGERS: Self = Self::buttons(&[Button::LeftTrigger, Button::RightTrigger]);
    pub const STICK_BUTTONS: Self = Self::buttons(&[Button::LeftStick, Button::RightStick]);
    pub const BACK_BUTTONS: Self = Self::buttons(&[Button::BackLeft, Button::BackRight]);
    pub const BUTTONS: Self = Self::buttons(Button::ALL);
    pub const LEFT_STICK: Self = Self::axis(Axis::LeftX);
    pub const RIGHT_STICK: Self = Self::axis(Axis::RightX);
    pub const AXES: Self = Self(((1 << Axis::ALL.len()) - 1) << 32);
    pub const GAMEPAD: Self = Self(Self::BUTTONS.0 | Self::AXES.0);
    pub const KEYBOARD: Self = Self(1 << 48);
    pub const MOUSE: Self = Self(1 << 49);
    pub const TOUCH: Self = Self(1 << 50);
    pub const POINTER: Self = Self(Self::MOUSE.0 | Self::TOUCH.0);
    pub const ALL: Self = Self(Self::GAMEPAD.0 | Self::KEYBOARD.0 | Self::POINTER.0);

    pub const fn button(button: Button) -> Self {
        if button.reserved() {
            Self::NONE
        } else {
            Self(1 << button as u8)
        }
    }

    const fn buttons(buttons: &[Button]) -> Self {
        let mut result = 0;
        let mut i = 0;
        while i < buttons.len() {
            result |= Self::button(buttons[i]).0;
            i += 1;
        }
        Self(result)
    }

    pub const fn axis(axis: Axis) -> Self {
        let bits = match axis {
            Axis::LeftX | Axis::LeftY => (1 << Axis::LeftX as u8) | (1 << Axis::LeftY as u8),
            Axis::RightX | Axis::RightY => (1 << Axis::RightX as u8) | (1 << Axis::RightY as u8),
            Axis::LeftTrigger | Axis::RightTrigger => 1 << axis as u8,
        };
        Self(bits << 32)
    }

    fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for InputMask {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}
impl Sub for InputMask {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self(self.0 & !rhs.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Screen {
    Main,
    Bottom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HitRegion {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl HitRegion {
    fn contains(self, (x, y): (i32, i32)) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuleAction {
    Receive,
    Block,
    Pass,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputRule {
    pub mask: InputMask,
    pub screen: Option<Screen>,
    pub region: Option<HitRegion>,
    pub action: RuleAction,
}

impl InputRule {
    pub const fn receive(mask: InputMask) -> Self {
        Self {
            mask,
            screen: None,
            region: None,
            action: RuleAction::Receive,
        }
    }
}

pub const RULES_PER_LAYER: usize = 16;

#[derive(Clone, Debug, Eq, PartialEq)]
struct Slot {
    instance: u64,
    // None is a revoked lease. Some(0) is a live, passive layer.
    count: Option<usize>,
    rules: [InputRule; RULES_PER_LAYER],
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            instance: 0,
            count: None,
            rules: [InputRule::receive(InputMask::NONE); RULES_PER_LAYER],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteError {
    InvalidInstance,
    TooManyRules,
    InvalidRegion,
}

/// A complete snapshot. Preserve disabled slots as tombstones until the next
/// focus generation. `set` with an empty slice keeps an instance alive but passive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputRoutes {
    pub revision: u64,
    slots: [Slot; InputLayer::ORDER.len()],
}

impl InputRoutes {
    pub fn new(revision: u64) -> Self {
        Self {
            revision,
            slots: Default::default(),
        }
    }

    pub fn set(&mut self, owner: InputOwner, rules: &[InputRule]) -> Result<(), RouteError> {
        let slot = &mut self.slots[owner.layer.index()];
        if owner.instance == 0
            || owner.instance < slot.instance
            || owner.instance == slot.instance && slot.count.is_none()
        {
            return Err(RouteError::InvalidInstance);
        }
        if rules.len() > RULES_PER_LAYER {
            return Err(RouteError::TooManyRules);
        }
        if rules.iter().any(|rule| {
            rule.region.is_some_and(|r| {
                r.left >= r.right
                    || r.top >= r.bottom
                    || rule.mask.intersects(InputMask::ALL - InputMask::POINTER)
            })
        }) {
            return Err(RouteError::InvalidRegion);
        }
        *slot = Slot {
            instance: owner.instance,
            count: Some(rules.len()),
            ..Default::default()
        };
        slot.rules[..rules.len()].copy_from_slice(rules);
        Ok(())
    }

    pub fn disable(&mut self, owner: InputOwner) -> Result<(), RouteError> {
        let slot = &mut self.slots[owner.layer.index()];
        if owner.instance == 0 || slot.instance != 0 && slot.instance != owner.instance {
            return Err(RouteError::InvalidInstance);
        }
        *slot = Slot {
            instance: owner.instance,
            ..Default::default()
        };
        Ok(())
    }

    pub(crate) fn succeeds(&self, old: &Self) -> bool {
        self.revision > old.revision
            && self.slots.iter().zip(&old.slots).all(|(next, old)| {
                if next.count.is_none() {
                    next.instance == old.instance
                } else {
                    next.instance > old.instance
                        || next.instance == old.instance && old.count.is_some()
                }
            })
    }

    pub(crate) fn foreground_instance(&self) -> Option<u64> {
        let slot = &self.slots[InputLayer::Foreground.index()];
        slot.count.map(|_| slot.instance)
    }

    /// The first matching rule wins within a layer. Pass skips that layer.
    pub fn resolve(
        &self,
        input: InputMask,
        screen: Screen,
        point: Option<(i32, i32)>,
    ) -> Option<InputOwner> {
        for (layer, slot) in InputLayer::ORDER.into_iter().zip(&self.slots) {
            let Some(count) = slot.count else { continue };
            let rules = &slot.rules[..count];
            let Some(rule) = rules.iter().find(|rule| {
                rule.mask.intersects(input)
                    && rule.screen.is_none_or(|s| s == screen)
                    && rule
                        .region
                        .is_none_or(|region| point.is_some_and(|p| region.contains(p)))
            }) else {
                continue;
            };
            match rule.action {
                RuleAction::Receive => {
                    return Some(InputOwner {
                        layer,
                        instance: slot.instance,
                    })
                }
                RuleAction::Block => return None,
                RuleAction::Pass => continue,
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputPhase {
    Press,
    Move,
    Repeat,
    Release,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContactKind {
    Touch(u64),
    Mouse(MouseButton),
    Key(Key),
}

/// `press` is strictly increasing across new contacts in one generation.
/// Bottom contacts additionally name the accepted BottomContacts group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Contact {
    pub press: u64,
    pub device: u64,
    pub kind: ContactKind,
    pub bottom_group: Option<u64>,
    pub point: (i32, i32),
}

impl Contact {
    pub(crate) fn screen(self) -> Screen {
        if self.bottom_group.is_some() {
            Screen::Bottom
        } else {
            Screen::Main
        }
    }

    pub(crate) fn owner(self, routes: &InputRoutes) -> Option<InputOwner> {
        let mask = match self.kind {
            ContactKind::Touch(_) => InputMask::TOUCH,
            ContactKind::Mouse(_) => InputMask::MOUSE,
            ContactKind::Key(_) => InputMask::KEYBOARD,
        };
        routes.resolve(mask, self.screen(), Some(self.point))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoutedAction {
    Navigation(Navigation),
    Contact(Contact),
}
