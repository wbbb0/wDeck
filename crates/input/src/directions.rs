//! Bounded, session-authorized direction instructions. No actions or application
//! names are interpreted on the input thread.
use crate::{Button, InputOwner, SourceLease};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectionEntry {
    pub sequence: Vec<Button>,
    pub keyboard: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirectionTable {
    pub entries: Vec<DirectionEntry>,
}

impl DirectionTable {
    pub const LIMIT: usize = 8;
    pub const STEPS: std::ops::RangeInclusive<usize> = 2..=6;

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.entries.len() > Self::LIMIT {
            return Err("at most eight direction instructions are supported");
        }
        for (i, entry) in self.entries.iter().enumerate() {
            if !Self::STEPS.contains(&entry.sequence.len())
                || entry
                    .sequence
                    .iter()
                    .any(|button| button.dpad_index().is_none())
            {
                return Err("direction instructions require two to six physical directions");
            }
            if self.entries[..i].iter().any(|other| {
                other.sequence.starts_with(&entry.sequence)
                    || entry.sequence.starts_with(&other.sequence)
            }) {
                return Err("direction instructions must be unique and prefix-free");
            }
        }
        Ok(())
    }
}

/// Worker-only capability. A completed instruction remains valid after its
/// modifier is released, but never after its source or authorization retires.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectionToken {
    pub generation: u64,
    pub version: u64,
    pub gesture: u64,
    /// The verified, paired chassis keyboard, never a client-supplied device.
    pub device: u64,
    pub owner: InputOwner,
    pub request: Option<u64>,
    pub(crate) keyboard_lease: SourceLease,
    pub(crate) pad_lease: SourceLease,
    pub(crate) authority: SourceLease,
}

impl DirectionToken {
    pub fn current(&self) -> bool {
        self.keyboard_lease.current() && self.pad_lease.current() && self.authority.current()
    }
}

/// Facts from one complete, timestamp-ordered group of the verified pair.
/// Kept inline so an axis report never allocates a second event list.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DirectionReport {
    pub command_release: bool,
    pub directions: u8,
}

impl DirectionReport {
    pub(crate) fn observe(&mut self, event: &crate::PhysicalEvent) {
        let Some((_, sample)) = event.sample() else {
            return;
        };
        match sample {
            crate::DeviceSample::Button { button, pressed } => {
                self.command_release |= button == Button::BackRight && !pressed;
                if pressed {
                    if let Some(index) = button.dpad_index() {
                        self.directions |= 1 << index;
                    }
                }
            }
            crate::DeviceSample::Axis { .. } => (),
        }
    }
}
