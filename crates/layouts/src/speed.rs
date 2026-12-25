//! Mouse speed is resolved separately from stick shape and scroll rate.
//! An absent preset row means follow the global value. Empty key = global.
use crate::{store, LayoutError, Result};
use rusqlite::{Connection, OptionalExtension};
use wdeck_input::{OutputMode, Preset, StickConfig, StickMode};

pub(crate) const DEFAULT: i32 = 1000;
#[derive(Clone, Copy)]
pub(crate) struct Speed {
    pub left: i32,
    pub right: Option<i32>,
}

impl Speed {
    pub const READING: Self = Self {
        left: 400,
        right: None,
    };
    pub fn from_legacy(preset: &Preset) -> Option<Self> {
        if preset.mode != OutputMode::KeyboardMouse {
            return None;
        }
        let mouse_speed = |stick: StickConfig| {
            (stick.mode == StickMode::Mouse).then(|| stick.speed.round() as i32)
        };
        let left = mouse_speed(preset.left_stick);
        let right = mouse_speed(preset.right_stick);
        let first = left.or(right)?;
        let second = right.unwrap_or(first);
        (first != DEFAULT || second != DEFAULT).then_some(Self {
            left: first,
            right: (first != second).then_some(second),
        })
    }
    pub fn load(db: &Connection, id: &str) -> Result<Option<Self>> {
        Ok(db
            .query_row(
                "SELECT speed,secondary FROM wdeck_layout_mouse WHERE preset=?1",
                [id],
                |r| {
                    Ok(Self {
                        left: r.get(0)?,
                        right: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }
    pub fn global(db: &Connection) -> Result<Self> {
        Ok(Self::load(db, "")?.unwrap_or(Self {
            left: DEFAULT,
            right: None,
        }))
    }
    pub fn resolve(db: &Connection, id: &str) -> Result<Self> {
        match Self::load(db, id)? {
            Some(speed) => Ok(speed),
            None => Self::global(db),
        }
    }
    pub fn save(self, db: &Connection, id: &str) -> Result<()> {
        if !id.is_empty() {
            store::row(db, id)?;
        }
        db.execute(
            "INSERT INTO wdeck_layout_mouse(preset,speed,secondary) VALUES(?1,?2,?3)
            ON CONFLICT(preset) DO UPDATE SET speed=excluded.speed,secondary=excluded.secondary",
            rusqlite::params![id, self.left, self.right],
        )?;
        Ok(())
    }
    pub fn inherit(db: &Connection, id: &str) -> Result<()> {
        if id.is_empty() {
            return Err(LayoutError::ReadOnly);
        }
        db.execute("DELETE FROM wdeck_layout_mouse WHERE preset=?1", [id])?;
        Ok(())
    }
    pub fn apply(self, p: &mut Preset) {
        for (stick, value) in [
            (Some(&mut p.left_stick), self.left),
            (p.fn_left_stick.as_mut(), self.left),
            (Some(&mut p.right_stick), self.right.unwrap_or(self.left)),
            (p.fn_right_stick.as_mut(), self.right.unwrap_or(self.left)),
        ] {
            if let Some(stick) = stick.filter(|stick| stick.mode == StickMode::Mouse) {
                stick.speed = value as f32;
            }
        }
    }
}
