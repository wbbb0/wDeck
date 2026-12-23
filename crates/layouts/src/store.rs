use crate::{LayoutError, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
use wdeck_input::{
    Axis, AxisCalibration, Binding, Button, DeviceInfo, DeviceSelector, OutputMode, Preset,
    StickConfig, TriggerConfig,
};

pub const DESKTOP_ID: &str = "desktop";
pub const GAMEPAD_ID: &str = "gamepad";
const MAX_CUSTOM: i64 = 96;
const MAX_ANCESTORS: usize = 16;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayoutPatch {
    pub bindings: BTreeMap<Button, Binding>,
    pub left_stick: Option<StickConfig>,
    pub right_stick: Option<StickConfig>,
    pub triggers: Option<TriggerConfig>,
}

impl LayoutPatch {
    pub fn apply(&self, mut base: Preset) -> Result<Preset> {
        base.bindings.extend(self.bindings.clone());
        if let Some(stick) = self.left_stick {
            base.left_stick = stick;
        }
        if let Some(stick) = self.right_stick {
            base.right_stick = stick;
        }
        if let Some(triggers) = self.triggers {
            base.triggers = triggers;
        }
        base.validate().map_err(|_| LayoutError::InvalidBinding)?;
        Ok(base)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModePatches {
    keyboard: LayoutPatch,
    gamepad: LayoutPatch,
}

impl ModePatches {
    pub(crate) fn for_mode(&self, mode: OutputMode) -> &LayoutPatch {
        match mode {
            OutputMode::KeyboardMouse => &self.keyboard,
            OutputMode::Gamepad => &self.gamepad,
        }
    }

    pub(crate) fn set(&mut self, mode: OutputMode, patch: LayoutPatch) {
        match mode {
            OutputMode::KeyboardMouse => self.keyboard = patch,
            OutputMode::Gamepad => self.gamepad = patch,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayoutInfo {
    pub id: String,
    pub name: String,
    pub base: Option<String>,
    pub mode: OutputMode,
}

pub fn install_schema(db: &Connection) -> Result<()> {
    let transaction = db.unchecked_transaction()?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS wdeck_layout_presets (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            name_key TEXT NOT NULL UNIQUE,
            base TEXT NOT NULL,
            patch TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS wdeck_layout_default (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            preset TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS wdeck_layout_owners (
            owner TEXT PRIMARY KEY,
            preset TEXT,
            patches TEXT NOT NULL DEFAULT '{}',
            revision INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS wdeck_layout_calibrations (
            path TEXT NOT NULL,
            device TEXT NOT NULL,
            axis TEXT NOT NULL,
            calibration TEXT NOT NULL,
            PRIMARY KEY (path, device, axis)
        );",
    )?;
    transaction.commit()?;
    Ok(())
}

pub fn preset(db: &Connection, owner: Option<&str>) -> Result<Preset> {
    preset_with_gamepad(db, owner, false)
}

pub fn preset_with_gamepad(
    db: &Connection,
    owner: Option<&str>,
    allow_virtual_gamepad: bool,
) -> Result<Preset> {
    let base = effective_base(db, owner, allow_virtual_gamepad)?;
    let overlays = owner
        .map(|owner| owner_row(db, owner))
        .transpose()?
        .unwrap_or_default();
    overlays.patches.for_mode(base.mode).apply(base)
}

pub fn name(db: &Connection, owner: Option<&str>) -> Result<String> {
    name_with_gamepad(db, owner, false)
}

pub fn name_with_gamepad(
    db: &Connection,
    owner: Option<&str>,
    allow_virtual_gamepad: bool,
) -> Result<String> {
    let (_, resolved) = effective_named(db, owner, allow_virtual_gamepad)?;
    Ok(resolved)
}

pub(crate) fn effective_base(db: &Connection, owner: Option<&str>, allow: bool) -> Result<Preset> {
    effective_named(db, owner, allow).map(|(preset, _)| preset)
}

fn effective_named(db: &Connection, owner: Option<&str>, allow: bool) -> Result<(Preset, String)> {
    let default = default_id(db)?;
    let assigned = owner
        .map(|owner| owner_row(db, owner))
        .transpose()?
        .and_then(|owner| owner.preset);
    for id in assigned.iter().chain(std::iter::once(&default)) {
        let (preset, name) = resolve(db, id)?;
        if allow || preset.mode == OutputMode::KeyboardMouse {
            return Ok((preset, name));
        }
    }
    Ok((Preset::desktop(), builtin_name(DESKTOP_ID).to_owned()))
}

pub fn list(db: &Connection, allow_virtual_gamepad: bool) -> Result<Vec<LayoutInfo>> {
    let mut layouts = vec![LayoutInfo {
        id: DESKTOP_ID.into(),
        name: builtin_name(DESKTOP_ID).into(),
        base: None,
        mode: OutputMode::KeyboardMouse,
    }];
    if allow_virtual_gamepad {
        layouts.push(LayoutInfo {
            id: GAMEPAD_ID.into(),
            name: builtin_name(GAMEPAD_ID).into(),
            base: None,
            mode: OutputMode::Gamepad,
        });
    }
    let mut statement =
        db.prepare("SELECT id,name,base FROM wdeck_layout_presets ORDER BY name_key,id LIMIT ?")?;
    let rows = statement.query_map([MAX_CUSTOM], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (id, name, base) = row?;
        let mode = resolve(db, &id)?.0.mode;
        if allow_virtual_gamepad || mode == OutputMode::KeyboardMouse {
            layouts.push(LayoutInfo {
                id,
                name,
                base: Some(base),
                mode,
            });
        }
    }
    Ok(layouts)
}

pub fn copy(
    db: &Connection,
    source: &str,
    name: &str,
    allow_virtual_gamepad: bool,
) -> Result<String> {
    let tx = db.unchecked_transaction()?;
    let mode = validate_mode(db, source, allow_virtual_gamepad)?;
    let mut ancestor = source.to_owned();
    for _ in 0..MAX_ANCESTORS {
        if matches!(ancestor.as_str(), DESKTOP_ID | GAMEPAD_ID) {
            break;
        }
        ancestor = row(db, &ancestor)?.base;
    }
    if !matches!(ancestor.as_str(), DESKTOP_ID | GAMEPAD_ID) {
        return Err(LayoutError::TooMany);
    }
    let count = db.query_row("SELECT COUNT(*) FROM wdeck_layout_presets", [], |row| {
        row.get::<_, i64>(0)
    })?;
    if count >= MAX_CUSTOM {
        return Err(LayoutError::TooMany);
    }
    let name = normalize_name(name)?;
    let key = name.to_lowercase();
    let preset_id = Uuid::new_v4().to_string();
    let result = db.execute(
        "INSERT INTO wdeck_layout_presets(id,name,name_key,base,patch) VALUES(?1,?2,?3,?4,'{}')",
        params![preset_id, name, key, source],
    );
    result.map_err(constraint_error)?;
    if resolve(db, &preset_id)?.0.mode != mode {
        return Err(LayoutError::Changed);
    }
    tx.commit()?;
    Ok(preset_id)
}

pub fn rename(db: &Connection, id: &str, new_name: &str) -> Result<()> {
    let name = normalize_name(new_name)?;
    let key = name.to_lowercase();
    let changed = db
        .execute(
            "UPDATE wdeck_layout_presets SET name=?2,name_key=?3,revision=revision+1 WHERE id=?1",
            params![id, name, key],
        )
        .map_err(constraint_error)?;
    if changed == 1 {
        Ok(())
    } else {
        Err(LayoutError::ReadOnly)
    }
}

pub fn delete(db: &Connection, id: &str) -> Result<()> {
    row(db, id)?;
    let changed = db.execute(
        "DELETE FROM wdeck_layout_presets WHERE id=?1
        AND NOT EXISTS (SELECT 1 FROM wdeck_layout_presets WHERE base=?1)
        AND NOT EXISTS (SELECT 1 FROM wdeck_layout_default WHERE preset=?1)
        AND NOT EXISTS (SELECT 1 FROM wdeck_layout_owners WHERE preset=?1)",
        [id],
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(LayoutError::InUse)
    }
}

pub fn associate(
    db: &Connection,
    owner: Option<&str>,
    id: Option<&str>,
    allow_virtual_gamepad: bool,
) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    if let Some(id) = id {
        validate_mode(db, id, allow_virtual_gamepad)?;
    }
    if let Some(owner) = owner {
        let owner = owner_id(owner)?;
        db.execute(
            "INSERT INTO wdeck_layout_owners(owner,preset) VALUES(?1,?2)
            ON CONFLICT(owner) DO UPDATE SET preset=excluded.preset,revision=revision+1",
            params![owner, id],
        )?;
    } else {
        db.execute(
            "INSERT INTO wdeck_layout_default(id,preset) VALUES(1,?1)
            ON CONFLICT(id) DO UPDATE SET preset=excluded.preset",
            [id.unwrap_or(DESKTOP_ID)],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn assigned_id(db: &Connection, owner: Option<&str>) -> Result<Option<String>> {
    match owner {
        Some(owner) => Ok(owner_row(db, owner)?.preset),
        None => default_id(db).map(Some),
    }
}

fn default_id(db: &Connection) -> Result<String> {
    Ok(db
        .query_row(
            "SELECT preset FROM wdeck_layout_default WHERE id=1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(|| DESKTOP_ID.to_owned()))
}

#[derive(Default)]
pub(crate) struct OwnerRow {
    pub(crate) preset: Option<String>,
    pub(crate) patches: ModePatches,
    pub(crate) revision: i64,
}

pub(crate) fn owner_row(db: &Connection, owner: &str) -> Result<OwnerRow> {
    let owner = owner_id(owner)?;
    let row = db
        .query_row(
            "SELECT preset,patches,revision FROM wdeck_layout_owners WHERE owner=?",
            [owner],
            |row| Ok((row.get(0)?, row.get::<_, String>(1)?, row.get(2)?)),
        )
        .optional()?;
    match row {
        Some((preset, data, revision)) => Ok(OwnerRow {
            preset,
            patches: decode(&data)?,
            revision,
        }),
        None => Ok(OwnerRow::default()),
    }
}

pub(crate) fn put_owner_patch(
    db: &Connection,
    owner: &str,
    mode: OutputMode,
    patch: LayoutPatch,
    expected: i64,
    allow: bool,
) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let base = effective_base(db, Some(owner), allow)?;
    if base.mode != mode {
        return Err(LayoutError::Changed);
    }
    patch.apply(base)?;
    let row = owner_row(db, owner)?;
    if row.revision != expected {
        return Err(LayoutError::Changed);
    }
    let mut patches = row.patches;
    patches.set(mode, patch);
    db.execute(
        "INSERT INTO wdeck_layout_owners(owner,preset,patches) VALUES(?1,NULL,?2)
        ON CONFLICT(owner) DO UPDATE SET patches=excluded.patches,revision=revision+1",
        params![owner_id(owner)?, encode(&patches)?],
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) struct PresetRow {
    pub(crate) name: String,
    pub(crate) base: String,
    pub(crate) patch: LayoutPatch,
    pub(crate) revision: i64,
}

pub(crate) fn row(db: &Connection, id: &str) -> Result<PresetRow> {
    if matches!(id, DESKTOP_ID | GAMEPAD_ID) {
        return Err(LayoutError::ReadOnly);
    }
    let (name, base, json, revision) = db
        .query_row(
            "SELECT name,base,patch,revision FROM wdeck_layout_presets WHERE id=?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, String>(2)?,
                    row.get(3)?,
                ))
            },
        )
        .optional()?
        .ok_or(LayoutError::Missing)?;
    Ok(PresetRow {
        name,
        base,
        patch: decode(&json)?,
        revision,
    })
}

pub(crate) fn put_preset_patch(
    db: &Connection,
    id: &str,
    patch: LayoutPatch,
    expected: i64,
    allow: bool,
) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let row = row(db, id)?;
    patch.apply(resolve(db, &row.base)?.0)?;
    validate_mode(db, id, allow)?;
    let changed = db.execute(
        "UPDATE wdeck_layout_presets SET patch=?2,revision=revision+1 WHERE id=?1 AND revision=?3",
        params![id, encode(&patch)?, expected],
    )?;
    if changed != 1 {
        return Err(LayoutError::Changed);
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn resolve(db: &Connection, id: &str) -> Result<(Preset, String)> {
    let mut current = id.to_owned();
    let mut visited = BTreeSet::new();
    let mut patches = Vec::new();
    let mut name = None;
    for _ in 0..=MAX_ANCESTORS {
        let mut preset = match current.as_str() {
            DESKTOP_ID => Preset::desktop(),
            GAMEPAD_ID => Preset::gamepad(),
            _ => {
                if !visited.insert(current.clone()) {
                    return Err(LayoutError::Database);
                }
                let row = row(db, &current)?;
                name.get_or_insert(row.name);
                patches.push(row.patch);
                current = row.base;
                continue;
            }
        };
        for patch in patches.iter().rev() {
            preset = patch.apply(preset)?;
        }
        return Ok((
            preset,
            name.unwrap_or_else(|| builtin_name(&current).to_owned()),
        ));
    }
    Err(LayoutError::TooMany)
}

fn validate_mode(db: &Connection, id: &str, allow: bool) -> Result<OutputMode> {
    let mode = resolve(db, id)?.0.mode;
    if !allow && mode == OutputMode::Gamepad {
        return Err(LayoutError::GamepadUnavailable);
    }
    Ok(mode)
}

fn builtin_name(id: &str) -> &'static str {
    if id == GAMEPAD_ID {
        "标准手柄"
    } else {
        "桌面键鼠"
    }
}

pub(crate) fn owner_id(owner: &str) -> Result<String> {
    let uuid = Uuid::parse_str(owner).map_err(|_| LayoutError::InvalidOwner)?;
    if uuid.is_nil() {
        return Err(LayoutError::InvalidOwner);
    }
    Ok(uuid.to_string())
}

fn normalize_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > 64
        || name.chars().any(|char| {
            char.is_control() || matches!(char, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        || [DESKTOP_ID, GAMEPAD_ID].contains(&name.to_ascii_lowercase().as_str())
        || name == builtin_name(DESKTOP_ID)
        || name == builtin_name(GAMEPAD_ID)
    {
        return Err(LayoutError::InvalidName);
    }
    Ok(name.to_owned())
}

fn encode(data: &impl Serialize) -> Result<String> {
    serde_json::to_string(data).map_err(|_| LayoutError::Database)
}

fn decode<T: serde::de::DeserializeOwned>(data: &str) -> Result<T> {
    if data.len() > 64 * 1024 {
        return Err(LayoutError::Database);
    }
    serde_json::from_str(data).map_err(|_| LayoutError::Database)
}

fn constraint_error(error: rusqlite::Error) -> LayoutError {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
        LayoutError::DuplicateName
    } else {
        LayoutError::Database
    }
}

pub(crate) fn stable_path(path: &str) -> bool {
    if matches!(path, "inputplumber:xb360" | "inputplumber:keyboard") {
        return true;
    }
    path.len() <= 512
        && !path.chars().any(char::is_control)
        && !path.contains("/../")
        && ["/dev/input/by-id/", "/dev/input/by-path/", "/sys/devices/"]
            .iter()
            .any(|prefix| {
                path.strip_prefix(prefix)
                    .is_some_and(|suffix| !suffix.is_empty())
            })
        && !path.rsplit('/').next().is_some_and(|name| {
            name.strip_prefix("event")
                .is_some_and(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

pub(crate) fn save_calibration(
    db: &Connection,
    device: &DeviceInfo,
    axis: Axis,
    calibration: AxisCalibration,
) -> Result<()> {
    if !calibration.valid(axis) {
        return Err(LayoutError::Calibration);
    }
    if !stable_path(&device.path) {
        return Ok(());
    }
    db.execute("INSERT INTO wdeck_layout_calibrations(path,device,axis,calibration)
        VALUES(?1,?2,?3,?4) ON CONFLICT(path,device,axis) DO UPDATE SET calibration=excluded.calibration",
        params![device.path, device.name, encode(&axis)?, encode(&calibration)?])?;
    Ok(())
}

pub fn apply_saved_calibrations(db: &Connection, devices: &mut [DeviceSelector]) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT axis,calibration FROM wdeck_layout_calibrations WHERE path=?1 AND device=?2",
    )?;
    for device in devices {
        let Some(path) = device.path.as_ref().filter(|path| stable_path(path)) else {
            continue;
        };
        for entry in statement.query_map(params![path, device.name], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (axis, calibration) = entry?;
            let axis: Axis = decode(&axis)?;
            let calibration: AxisCalibration = decode(&calibration)?;
            if calibration.valid(axis) {
                device.calibration.insert(axis, calibration);
            }
        }
    }
    Ok(())
}
