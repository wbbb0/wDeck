use super::*;
use wdeck_input::SystemAction;

pub(super) fn install(db: &Transaction<'_>) -> Result<()> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='wdeck_layout_shortcuts_v1')",
        [], |row| row.get(0),
    )?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS wdeck_layout_shortcuts_v1 (
            id INTEGER PRIMARY KEY CHECK (id=1),
            bindings TEXT NOT NULL,
            revision INTEGER NOT NULL CHECK (revision>=0)
        );",
    )?;
    companion::install(db)?;
    if !installed {
        db.execute("INSERT INTO wdeck_layout_shortcuts_v1 VALUES(1,'{}',0)", [])?;
        companion::migrate(db)?;
    }
    Ok(())
}

fn defaults() -> BTreeMap<Button, Binding> {
    BTreeMap::from([
        (
            Button::Up,
            Binding::System {
                action: SystemAction::ToggleKeyboard,
            },
        ),
        (
            Button::Down,
            Binding::SwitchApplication {
                id: wdeck_protocol::SYSTEM_MONITOR_ID.into(),
            },
        ),
    ])
}

#[cfg(test)]
pub(crate) fn factory() -> LayoutPreset {
    LayoutPreset::builtin(
        Preset {
            fn_bindings: defaults(),
            ..Preset::desktop()
        },
        0,
    )
}

/// Built-in shortcut defaults, including read-only legacy customizations.
pub fn system_shortcuts(db: &Connection) -> Result<Preset> {
    Ok(builtin(db, Preset::desktop())?.value)
}

pub(super) fn builtin(db: &Connection, mut preset: Preset) -> Result<LayoutPreset> {
    // The previous editor stored a single delta shared by every template.
    // Retain it on upgrade without rewriting existing choices or user presets.
    let (patch, revision) = shortcuts(db)?;
    preset.fn_bindings = defaults();
    Ok(LayoutPreset::builtin(patch.apply(preset)?, revision))
}

fn validate(patch: &LayoutPatch) -> Result<()> {
    if patch.len() != patch.fn_bindings.len()
        || patch.fn_bindings.iter().any(|(key, binding)| {
            !key.shortcut_key()
                || match binding {
                    None
                    | Some(
                        Binding::Disabled
                        | Binding::System {
                            action: SystemAction::ToggleKeyboard | SystemAction::RemoteInput,
                        },
                    ) => false,
                    Some(Binding::SwitchApplication { id }) => {
                        !wdeck_input::valid_application_id(id)
                    }
                    _ => true,
                }
        })
    {
        return Err(LayoutError::InvalidBinding);
    }
    Ok(())
}

pub(crate) fn shortcuts(db: &Connection) -> Result<(LayoutPatch, i64)> {
    let (json, revision) = db.query_row(
        "SELECT bindings,revision FROM wdeck_layout_shortcuts_v1 WHERE id=1",
        [],
        |row| Ok((row.get::<_, String>(0)?, row.get(1)?)),
    )?;
    let patch = LayoutPatch {
        fn_bindings: decode(&json)?,
        ..Default::default()
    };
    validate(&patch)?;
    Ok((patch, revision))
}

pub(crate) fn shortcut_revision(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT revision FROM wdeck_layout_shortcuts_v1 WHERE id=1",
        [],
        |row| row.get(0),
    )?)
}

// Simulate writes by a downgraded editor. Current clients edit layout layers.
#[cfg(test)]
pub(crate) fn put_shortcuts(db: &Connection, patch: &LayoutPatch, expected: i64) -> Result<()> {
    validate(patch)?;
    let defaults = defaults();
    let mut changes = patch.fn_bindings.clone();
    changes.retain(|key, value| value.as_ref() != defaults.get(key));
    let changed = db.execute(
        "UPDATE wdeck_layout_shortcuts_v1 SET bindings=?1,revision=?2 WHERE id=1 AND revision=?3",
        params![
            encode(&changes)?,
            expected.checked_add(1).ok_or(LayoutError::Changed)?,
            expected
        ],
    )?;
    if changed == 0 {
        return Err(LayoutError::Changed);
    }
    Ok(())
}
