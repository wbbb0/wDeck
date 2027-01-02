//! Device policy is selected once, after platform identification. Only a
//! leased keyboard of the paired controller can use chassis-specific rules.
use crate::{Button, Preset, StickSide, SystemAction};
use std::{
    sync::Weak,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SystemKeys {
    #[default]
    Generic,
    Odin3,
    PocketDs,
}

impl SystemKeys {
    pub const fn direction_button(self) -> Option<Button> {
        match self {
            Self::Odin3 | Self::PocketDs => Some(Button::BackRight),
            Self::Generic => None,
        }
    }
    pub(crate) const DOUBLE: Duration = Duration::from_millis(230);
    pub(crate) const HOLD: Duration = Duration::from_millis(400);
    pub(crate) const UI_MODIFIER: Button = Button::BackLeft;

    pub const fn quick_hold(self) -> bool {
        matches!(self, Self::Odin3 | Self::PocketDs)
    }

    /// None means no chassis action. The caller then uses the normal
    /// modifier, explicit binding (including Disabled), or mode fallback.
    /// Only the foreground game supplies a preset.
    pub fn default_action(
        self,
        button: Button,
        game: Option<(&Preset, bool)>,
    ) -> Option<SystemAction> {
        if self != Self::PocketDs || button != Button::Extra {
            return None;
        }
        if let Some((preset, layer)) = game {
            if preset.fn_button == Some(button)
                || layer && preset.fn_bindings.contains_key(&button)
                || preset.bindings.contains_key(&button)
            {
                return None;
            }
        }
        Some(SystemAction::Screenshot)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScreenshotSource {
    Chassis,
    Layout,
    Mapped { request: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemControl {
    Button(Button),
    Stick {
        side: StickSide,
        direction: crate::Navigation,
    },
}

/// A worker-local capability. No wire format and no client command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScreenshotPress {
    pub generation: u64,
    pub gesture: u64,
    pub device: u64,
    pub pressed_at: Instant,
    pub control: SystemControl,
    pub source: ScreenshotSource,
    pub(crate) lease: SourceLease,
}

impl ScreenshotPress {
    /// The triggering edge, independent of worker or actor queueing. A
    /// mapped button never inherits the chassis hold interval.
    pub fn due_at(&self) -> Instant {
        match (self.source, self.control) {
            (ScreenshotSource::Chassis, SystemControl::Button(Button::QuickAccess)) => {
                self.pressed_at + SystemKeys::HOLD
            }
            _ => self.pressed_at,
        }
    }

    pub fn current(&self) -> bool {
        self.lease.current()
    }
}

/// A reconnect, even with the same numeric ID, cannot renew an old press.
#[derive(Clone, Debug)]
pub(crate) struct SourceLease(pub Weak<()>);

impl SourceLease {
    pub(crate) fn current(&self) -> bool {
        self.0.strong_count() != 0
    }
}
impl PartialEq for SourceLease {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for SourceLease {}
