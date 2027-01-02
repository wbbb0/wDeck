use crate::{speed::Speed, LayoutError, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
use wdeck_input::{
    Axis, AxisCalibration, Binding, Button, DeviceInfo, DeviceSelector, MouseButton, OutputMode,
    Preset, StickConfig, StickMode, TriggerConfig, XboxStick,
};

use companion::Scope;

mod companion;
mod directions;
pub use directions::{default_directions, direction_title, validate_directions, DirectionBinding};
#[cfg(test)]
mod direction_tests;
#[cfg(test)]
mod shortcut_tests;
mod shortcuts;
pub(crate) mod xbox;
pub use shortcuts::system_shortcuts;
pub(crate) use shortcuts::{factory, put_shortcuts, shortcut_revision, shortcuts};

pub const DESKTOP_ID: &str = "desktop";
pub(crate) const XBOX_ID: &str = "xbox";
pub(crate) const XBOX_NAME: &str = "Xbox 手柄";
pub const GAMEPAD_ID: &str = "gamepad";
pub(crate) const VN_EXAMPLE_ID: &str = "example-vn";
pub(crate) const VN_EXAMPLE_NAME: &str = "VN 阅读示例";
const MAX_CUSTOM: i64 = 96;
const MAX_ANCESTORS: usize = 16;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayoutPatch {
    /// None follows the parent table; an empty table explicitly disables instructions.
    #[serde(skip)]
    pub directions: Option<Vec<DirectionBinding>>,
    pub bindings: BTreeMap<Button, Binding>,
    pub left_stick: Option<StickConfig>,
    pub right_stick: Option<StickConfig>,
    pub triggers: Option<TriggerConfig>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_override"
    )]
    pub fn_button: Option<Option<Button>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fn_bindings: BTreeMap<Button, Option<Binding>>,
    /// Companion-only migration state. An explicit Fn reset remains in fn_bindings.
    #[serde(skip)]
    #[doc(hidden)]
    pub legacy_down: bool,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_override"
    )]
    pub fn_left_stick: Option<Option<StickConfig>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_override"
    )]
    pub fn_right_stick: Option<Option<StickConfig>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub left_directions: BTreeMap<Direction, Binding>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub right_directions: BTreeMap<Direction, Binding>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_override"
    )]
    pub fn_left_directions: Option<Option<BTreeMap<Direction, Option<Binding>>>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_override"
    )]
    pub fn_right_directions: Option<Option<BTreeMap<Direction, Option<Binding>>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xbox_left: Option<XboxStick>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xbox_right: Option<XboxStick>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_override"
    )]
    pub fn_xbox_left: Option<Option<XboxStick>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_override"
    )]
    pub fn_xbox_right: Option<Option<XboxStick>>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Up,
    Right,
    Down,
    Left,
}

impl Direction {
    pub(crate) const ALL: [Self; 4] = [Self::Up, Self::Right, Self::Down, Self::Left];

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

// Omission keeps the parent's override. Null restores the resolved base layer.
fn read_override<'de, D, T>(value: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(value).map(Some)
}

impl LayoutPatch {
    fn inherited_down(&self) -> bool {
        self.legacy_down
            && self.bindings.contains_key(&Button::Down)
            && !self.fn_bindings.contains_key(&Button::Down)
    }

    pub(crate) fn normalize_legacy_down(&mut self) {
        self.legacy_down = self.inherited_down();
    }

    pub(crate) fn overrides_fn(&self, button: Button) -> bool {
        self.fn_bindings.contains_key(&button) || button == Button::Down && self.inherited_down()
    }

    pub(crate) fn follow_fn(&mut self, button: Button) {
        self.fn_bindings.remove(&button);
        if button == Button::Down {
            self.legacy_down = false;
        }
    }

    fn fn_keys(&self) -> impl Iterator<Item = Button> + '_ {
        self.fn_bindings
            .keys()
            .copied()
            .chain(self.inherited_down().then_some(Button::Down))
    }

    pub fn apply(&self, base: Preset) -> Result<Preset> {
        let base = self.preview(base)?;
        base.validate().map_err(|_| LayoutError::InvalidBinding)?;
        Ok(base)
    }

    pub(crate) fn preview(&self, mut base: Preset) -> Result<Preset> {
        if let Some(table) = &self.directions {
            validate_directions(table)?;
        }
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
        if let Some(button) = self.fn_button {
            base.fn_button = button;
        }
        if self.inherited_down() {
            base.fn_bindings.remove(&Button::Down);
        }
        for (&button, binding) in &self.fn_bindings {
            if button.reserved() {
                return Err(LayoutError::InvalidBinding);
            }
            if let Some(binding) = binding {
                base.fn_bindings.insert(button, binding.clone());
            } else {
                base.fn_bindings.remove(&button);
            }
        }
        if let Some(stick) = self.fn_left_stick {
            base.fn_left_stick = stick;
        }
        if let Some(stick) = self.fn_right_stick {
            base.fn_right_stick = stick;
        }
        for (index, (directions, overlay)) in [
            (&self.left_directions, &self.fn_left_directions),
            (&self.right_directions, &self.fn_right_directions),
        ]
        .into_iter()
        .enumerate()
        {
            for (direction, binding) in directions {
                base.stick_directions[index][direction.index()] = binding.clone();
            }
            let inherited = &mut base.fn_stick_direction_inherit[index];
            let resolved = &mut base.fn_stick_directions[index];
            match overlay {
                Some(Some(directions)) => {
                    let layer = resolved.get_or_insert_with(|| {
                        *inherited = [true; 4];
                        base.stick_directions[index].clone()
                    });
                    for (direction, binding) in directions {
                        let direction = direction.index();
                        inherited[direction] = binding.is_none();
                        if let Some(binding) = binding {
                            layer[direction] = binding.clone();
                        }
                    }
                }
                Some(None) => {
                    *inherited = [false; 4];
                    *resolved = None;
                }
                None => {}
            }
            if inherited.iter().all(|&inherits| inherits) {
                *inherited = [false; 4];
                *resolved = None;
            }
            if let Some(layer) = resolved {
                for (direction, value) in layer.iter_mut().enumerate() {
                    if inherited[direction] {
                        *value = base.stick_directions[index][direction].clone();
                    }
                }
            }
        }
        for (index, (stick, layer)) in [
            (self.xbox_left, self.fn_xbox_left),
            (self.xbox_right, self.fn_xbox_right),
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(stick) = stick {
                base.xbox_sticks[index] = Some(stick);
            }
            if let Some(layer) = layer {
                base.fn_xbox_sticks[index] = layer;
            }
        }
        Ok(base)
    }

    pub(crate) fn changes_stick(&self, right: bool, fn_layer: bool) -> bool {
        match (right, fn_layer) {
            (false, false) => {
                self.left_stick.is_some()
                    || !self.left_directions.is_empty()
                    || self.xbox_left.is_some()
            }
            (true, false) => {
                self.right_stick.is_some()
                    || !self.right_directions.is_empty()
                    || self.xbox_right.is_some()
            }
            (false, true) => {
                self.fn_left_stick.is_some()
                    || self.fn_left_directions.is_some()
                    || self.fn_xbox_left.is_some()
            }
            (true, true) => {
                self.fn_right_stick.is_some()
                    || self.fn_right_directions.is_some()
                    || self.fn_xbox_right.is_some()
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.bindings.len()
            + usize::from(self.directions.is_some())
            + usize::from(self.xbox_left.is_some())
            + usize::from(self.xbox_right.is_some())
            + usize::from(self.fn_xbox_left.is_some())
            + usize::from(self.fn_xbox_right.is_some())
            + usize::from(self.left_stick.is_some())
            + usize::from(self.right_stick.is_some())
            + usize::from(self.triggers.is_some())
            + usize::from(self.fn_button.is_some())
            + self.fn_bindings.len()
            + usize::from(self.inherited_down())
            + usize::from(self.fn_left_stick.is_some())
            + usize::from(self.fn_right_stick.is_some())
            + self.left_directions.len()
            + self.right_directions.len()
            + self
                .fn_left_directions
                .as_ref()
                .map_or(0, patch_direction_count)
            + self
                .fn_right_directions
                .as_ref()
                .map_or(0, patch_direction_count)
    }
}

fn patch_direction_count(directions: &Option<BTreeMap<Direction, Option<Binding>>>) -> usize {
    directions.as_ref().map_or(1, BTreeMap::len)
}

pub(crate) fn vn_example() -> LayoutPatch {
    LayoutPatch {
        bindings: BTreeMap::from([
            (
                Button::West,
                Binding::Scroll {
                    horizontal: 0,
                    vertical: 1,
                },
            ),
            (
                Button::North,
                Binding::Scroll {
                    horizontal: 0,
                    vertical: -1,
                },
            ),
            (
                Button::RightShoulder,
                Binding::MouseButton {
                    button: MouseButton::Right,
                },
            ),
        ]),
        left_stick: Some(StickConfig {
            speed: Speed::READING.left as f32,
            exponent: 2.5,
            ..StickConfig::for_mode(StickMode::Mouse)
        }),
        right_stick: Some(StickConfig {
            speed: 12.0,
            ..StickConfig::for_mode(StickMode::Scroll)
        }),
        ..LayoutPatch::default()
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
            OutputMode::MappedXbox => {
                unreachable!("private Xbox uses its own patch record")
            }
        }
    }

    pub(crate) fn set(&mut self, mode: OutputMode, patch: LayoutPatch) {
        match mode {
            OutputMode::KeyboardMouse => self.keyboard = patch,
            OutputMode::Gamepad => self.gamepad = patch,
            OutputMode::MappedXbox => {
                unreachable!("private Xbox uses its own patch record")
            }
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
    let transaction = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let had_mouse_policy: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='wdeck_layout_mouse')",
        [],
        |row| row.get(0),
    )?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS wdeck_layout_presets (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            name_key TEXT NOT NULL UNIQUE,
            base TEXT NOT NULL,
            patch TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS wdeck_layout_order (
            preset TEXT PRIMARY KEY,
            position INTEGER NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS wdeck_layout_remove_order AFTER DELETE ON wdeck_layout_presets
        BEGIN DELETE FROM wdeck_layout_order WHERE preset=OLD.id; END;
        CREATE TABLE IF NOT EXISTS wdeck_layout_mouse (
            preset TEXT PRIMARY KEY,
            speed INTEGER NOT NULL CHECK(speed BETWEEN 1 AND 4000),
            secondary INTEGER CHECK(secondary BETWEEN 1 AND 4000)
        );
        CREATE TRIGGER IF NOT EXISTS wdeck_layout_mouse_delete AFTER DELETE ON wdeck_layout_presets
        BEGIN DELETE FROM wdeck_layout_mouse WHERE preset=OLD.id; END;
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
        CREATE TABLE IF NOT EXISTS wdeck_layout_choices (
            owner TEXT PRIMARY KEY,
            native INTEGER NOT NULL CHECK (native IN (0,1))
        );
        CREATE TABLE IF NOT EXISTS wdeck_layout_calibrations (
            path TEXT NOT NULL,
            device TEXT NOT NULL,
            axis TEXT NOT NULL,
            calibration TEXT NOT NULL,
            PRIMARY KEY (path, device, axis)
        );",
    )?;
    transaction.execute_batch(xbox::SCHEMA)?;
    shortcuts::install(&transaction)?;
    // Table creation and migration commit together. Removing a preset's
    // explicit speed later must leave it following the global policy.
    if !had_mouse_policy {
        migrate_mouse_policy(&transaction)?;
    }
    transaction.commit()?;
    Ok(())
}

fn migrate_mouse_policy(db: &Connection) -> Result<()> {
    let mut statement = db.prepare("SELECT id FROM wdeck_layout_presets")?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        let legacy = resolve_layout_unscaled(db, &id)?.preset;
        if let Some(speed) = Speed::from_legacy(&legacy) {
            speed.save(db, &id)?;
        }
    }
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
    Ok(configured(db, owner, allow_virtual_gamepad)?.1.preset.value)
}

pub fn name(db: &Connection, owner: Option<&str>) -> Result<String> {
    name_with_gamepad(db, owner, false)
}

pub fn name_with_gamepad(
    db: &Connection,
    owner: Option<&str>,
    allow_virtual_gamepad: bool,
) -> Result<String> {
    let owner = load_owner(db, owner)?;
    effective_named(db, &owner, allow_virtual_gamepad).map(|(_, layout)| layout.name)
}

pub(crate) fn effective_base(
    db: &Connection,
    owner: Option<&str>,
    allow: bool,
) -> Result<LayoutPreset> {
    let owner = load_owner(db, owner)?;
    effective_named(db, &owner, allow).map(|(_, layout)| layout.preset)
}

/// Only a compiled run patch ties a layout to a particular private controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutSource {
    Installation,
    Default,
    Fallback,
    XboxRun(Uuid),
    Manual(crate::BuiltinLayout),
}

#[derive(Clone, PartialEq)]
pub(crate) struct LayoutPreset {
    pub(crate) value: Preset,
    pub(crate) directions: Vec<DirectionBinding>,
    pub(crate) inherits_builtin_fn_source: bool,
    pub(crate) shortcut_revision: i64,
    pub(crate) shortcuts: BTreeMap<Button, Binding>,
    pub(crate) preset_fn_keys: BTreeSet<Button>,
    pub(crate) owner_fn_keys: BTreeSet<Button>,
    // Reapply this binding if a derived layout moves the Fn source away.
    shadowed_fn: Option<(Button, Binding)>,
}

impl LayoutPreset {
    fn builtin(value: Preset, shortcut_revision: i64) -> Self {
        Self {
            directions: default_directions(),
            shortcut_revision,
            shortcuts: value.fn_bindings.clone(),
            value,
            preset_fn_keys: BTreeSet::new(),
            owner_fn_keys: BTreeSet::new(),
            shadowed_fn: None,
            inherits_builtin_fn_source: true,
        }
    }

    pub(crate) fn apply(mut self, patch: &LayoutPatch) -> Result<Self> {
        self.inherits_builtin_fn_source &= patch.fn_button.is_none();
        // Keep saved base bindings active when a built-in modifier starts using their button.
        if self.inherits_builtin_fn_source
            && self.value.mode != OutputMode::MappedXbox
            && self
                .value
                .fn_button
                .is_some_and(|button| patch.bindings.contains_key(&button))
        {
            self.value.fn_button = None;
        }
        if let Some((key, value)) = self.shadowed_fn.take() {
            self.value.fn_bindings.insert(key, value);
        }
        self.value = patch.apply(self.value)?;
        if let Some(table) = &patch.directions {
            self.directions.clone_from(table);
        }
        if let Some(key) = self.value.fn_button {
            self.shadowed_fn = self
                .value
                .fn_bindings
                .remove(&key)
                .map(|value| (key, value));
        }
        Ok(self)
    }

    fn apply_owner(mut self, patch: &LayoutPatch) -> Result<Self> {
        self.owner_fn_keys.extend(patch.fn_keys());
        self.apply(patch)
    }
}

impl std::ops::Deref for LayoutPreset {
    type Target = Preset;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

pub(crate) struct ResolvedLayout {
    pub(crate) speed: Option<Speed>,
    pub(crate) name: String,
    pub(crate) preset: LayoutPreset,
    pub(crate) builtin: &'static str,
    pub(crate) layers: Vec<(String, LayoutPatch)>,
    pub(crate) owner_patch: LayoutPatch,
    pub(crate) temporary_patch: LayoutPatch,
}

fn load_owner(db: &Connection, owner: Option<&str>) -> Result<OwnerRow> {
    Ok(owner
        .map(|owner| owner_row(db, owner))
        .transpose()?
        .unwrap_or_default())
}

pub(crate) fn configured(
    db: &Connection,
    owner: Option<&str>,
    allow: bool,
) -> Result<(LayoutSource, ResolvedLayout)> {
    let owner = load_owner(db, owner)?;
    let (selection, mut layout) = effective_named(db, &owner, allow)?;
    layout.owner_patch = owner.patches.for_mode(layout.preset.mode).clone();
    layout.preset = layout.preset.apply_owner(&layout.owner_patch)?;
    if let Some(speed) = layout.speed {
        speed.apply(&mut layout.preset.value);
    }
    Ok((selection, layout))
}

fn effective_named(
    db: &Connection,
    owner: &OwnerRow,
    allow: bool,
) -> Result<(LayoutSource, ResolvedLayout)> {
    let default = default_id(db)?;
    let mut default_selection = LayoutSource::Default;
    if let Some(id) = owner.preset.as_deref() {
        let layout = resolve_layout(db, id)?;
        if allow || layout.preset.mode == OutputMode::KeyboardMouse {
            return Ok((LayoutSource::Installation, layout));
        }
        default_selection = LayoutSource::Fallback;
    }
    let layout = resolve_layout(db, &default)?;
    if allow || layout.preset.mode == OutputMode::KeyboardMouse {
        return Ok((default_selection, layout));
    }
    Ok((LayoutSource::Fallback, resolve_layout(db, DESKTOP_ID)?))
}

pub fn list(db: &Connection, allow_virtual_gamepad: bool) -> Result<Vec<LayoutInfo>> {
    ordered_list(db, allow_virtual_gamepad, false)
}

pub(crate) fn ordered_list(
    db: &Connection,
    allow_virtual_gamepad: bool,
    example: bool,
) -> Result<Vec<LayoutInfo>> {
    library(db, allow_virtual_gamepad, false, example)
}

pub(crate) fn library(
    db: &Connection,
    allow_virtual_gamepad: bool,
    show_xbox: bool,
    example: bool,
) -> Result<Vec<LayoutInfo>> {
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
    if show_xbox {
        layouts.push(LayoutInfo {
            id: XBOX_ID.into(),
            name: XBOX_NAME.into(),
            base: None,
            mode: OutputMode::MappedXbox,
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
        let (id, name, mut base) = row?;
        let mode = if xbox::profile(db, &id)? {
            if !show_xbox {
                continue;
            }
            if base == GAMEPAD_ID {
                base = XBOX_ID.into();
            }
            OutputMode::MappedXbox
        } else {
            resolve(db, &id)?.0.mode
        };
        if mode != OutputMode::Gamepad || allow_virtual_gamepad {
            layouts.push(LayoutInfo {
                id,
                name,
                base: Some(base),
                mode,
            });
        }
    }
    if example {
        layouts.insert(
            0,
            LayoutInfo {
                id: VN_EXAMPLE_ID.into(),
                name: VN_EXAMPLE_NAME.into(),
                base: None,
                mode: OutputMode::KeyboardMouse,
            },
        );
    }
    let mut query = db.prepare("SELECT preset,position FROM wdeck_layout_order")?;
    let order = query
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    if !order.is_empty() {
        layouts.sort_by_key(|layout| order.get(&layout.id).copied().unwrap_or(i64::MAX));
    }
    Ok(layouts)
}

/// Reorder only the displayed slots, leaving unavailable gamepad rows in place.
pub(crate) fn reorder(
    db: &Connection,
    gamepad: bool,
    xbox: bool,
    source: &str,
    before: Option<&str>,
) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let all = library(&tx, true, true, true)?;
    let visible = |layout: &LayoutInfo| match layout.mode {
        OutputMode::MappedXbox => xbox,
        OutputMode::Gamepad => gamepad,
        _ => true,
    };
    let mut ids: Vec<_> = all
        .iter()
        .filter(|p| visible(p))
        .map(|p| p.id.as_str())
        .collect();
    let old = ids
        .iter()
        .position(|&id| id == source)
        .ok_or(LayoutError::Changed)?;
    let moved = ids.remove(old);
    let at = match before {
        Some(next) => ids
            .iter()
            .position(|&id| id == next)
            .ok_or(LayoutError::Changed)?,
        None => ids.len(),
    };
    ids.insert(at, moved);
    let mut reordered = ids.into_iter();
    tx.execute("DELETE FROM wdeck_layout_order", [])?;
    {
        let mut insert =
            tx.prepare("INSERT INTO wdeck_layout_order(preset,position) VALUES(?1,?2)")?;
        for (position, layout) in all.iter().enumerate() {
            let id = if visible(layout) {
                reordered.next().ok_or(LayoutError::Changed)?
            } else {
                &layout.id
            };
            insert.execute(params![id, position as i64])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn copy(
    db: &Connection,
    source: &str,
    name: &str,
    allow_virtual_gamepad: bool,
) -> Result<String> {
    create(db, source, name, allow_virtual_gamepad, None)
}

pub(crate) fn create(
    db: &Connection,
    source: &str,
    name: &str,
    allow_virtual_gamepad: bool,
    edited: Option<&LayoutPatch>,
) -> Result<String> {
    let tx = db.unchecked_transaction()?;
    // A regular desktop parent keeps the copied row readable by older versions.
    let speed = if source == VN_EXAMPLE_ID {
        Some(Speed::READING)
    } else if edited.is_none() {
        Speed::load(db, source)?
    } else {
        None
    };
    let (source, patch) = if source == VN_EXAMPLE_ID {
        (DESKTOP_ID, vn_example())
    } else {
        (source, LayoutPatch::default())
    };
    let mode = validate_mode(db, source, allow_virtual_gamepad)?;
    let mut ancestor = source.to_owned();
    for _ in 0..MAX_ANCESTORS {
        if matches!(ancestor.as_str(), DESKTOP_ID | GAMEPAD_ID | XBOX_ID) {
            break;
        }
        ancestor = row(db, &ancestor)?.base;
    }
    if !matches!(ancestor.as_str(), DESKTOP_ID | GAMEPAD_ID | XBOX_ID) {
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
    let mut edited = edited.unwrap_or(&patch).clone();
    resolve(&tx, source)?.0.apply(&edited)?;
    let placeholder = LayoutPatch::default();
    let actions = Scope::named(&preset_id, source).project(&mut edited, mode, &placeholder);
    let xbox = mode == OutputMode::MappedXbox;
    let result = db.execute(
        "INSERT INTO wdeck_layout_presets(id,name,name_key,base,patch) VALUES(?1,?2,?3,?4,?5)",
        params![
            preset_id,
            name,
            key,
            if source == XBOX_ID {
                GAMEPAD_ID
            } else {
                source
            },
            encode(if xbox { &placeholder } else { &edited })?
        ],
    );
    result.map_err(constraint_error)?;
    if xbox {
        xbox::save_profile(&tx, &preset_id, &edited)?;
    }
    actions.save(&tx, 1)?;
    if let Some(speed) = speed {
        speed.save(db, &preset_id)?;
    }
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
        AND NOT EXISTS (SELECT 1 FROM wdeck_layout_owners WHERE preset=?1)
        AND NOT EXISTS (SELECT 1 FROM wdeck_layout_xbox_owners_v1 WHERE selected=?1)
        AND NOT EXISTS (SELECT 1 FROM wdeck_layout_xbox_patches_v1 WHERE base=?1)",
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
    select(db, owner, id, allow_virtual_gamepad, false)
}

pub(crate) fn select(
    db: &Connection,
    owner: Option<&str>,
    id: Option<&str>,
    allow_virtual_gamepad: bool,
    native: bool,
) -> Result<()> {
    if let Some(id) = id {
        if matches!(id, XBOX_ID | xbox::GAME_XBOX_ID) || xbox::profile(db, id)? {
            let owner = owner
                .filter(|_| native)
                .ok_or(LayoutError::GamepadUnavailable)?;
            return xbox::select(db, owner, id);
        }
    }
    let tx = db.unchecked_transaction()?;
    if let Some(id) = id {
        validate_mode(db, id, allow_virtual_gamepad)?;
    }
    if let Some(owner) = owner {
        let owner = owner_id(owner)?;
        db.execute(
            "INSERT OR REPLACE INTO wdeck_layout_choices(owner,native) VALUES(?1,?2)",
            params![owner, false],
        )?;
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

pub(crate) fn choice(db: &Connection, owner: &str) -> Result<Option<bool>> {
    Ok(db
        .query_row(
            "SELECT native FROM wdeck_layout_choices WHERE owner=?1",
            [owner_id(owner)?],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn assigned_id(db: &Connection, owner: Option<&str>) -> Result<Option<String>> {
    match owner {
        Some(owner) if choice(db, owner)? == Some(true) => xbox::assigned(db, owner).map(Some),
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
    let mut row = raw_owner_row(db, &owner)?;
    if row.revision > 0 {
        Scope::owner(&owner, OutputMode::KeyboardMouse).load(db, &mut row.patches.keyboard)?;
        Scope::owner(&owner, OutputMode::Gamepad).load(db, &mut row.patches.gamepad)?;
    }
    Ok(row)
}

fn raw_owner_row(db: &Connection, owner: &str) -> Result<OwnerRow> {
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
    base.apply(&patch)?;
    let owner = owner_id(owner)?;
    let row = raw_owner_row(db, &owner)?;
    if row.revision != expected {
        return Err(LayoutError::Changed);
    }
    let mut patches = row.patches;
    let mut patch = patch;
    let actions = Scope::owner(&owner, mode).project(&mut patch, mode, patches.for_mode(mode));
    patches.set(mode, patch);
    db.execute(
        "INSERT INTO wdeck_layout_owners(owner,preset,patches) VALUES(?1,NULL,?2)
        ON CONFLICT(owner) DO UPDATE SET patches=excluded.patches,revision=revision+1",
        params![owner, encode(&patches)?],
    )?;
    actions.save(&tx, expected.checked_add(1).ok_or(LayoutError::Changed)?)?;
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
    let mut row = raw_row(db, id)?;
    Scope::named(id, &row.base).load(db, &mut row.patch)?;
    Ok(row)
}

fn raw_row(db: &Connection, id: &str) -> Result<PresetRow> {
    if matches!(id, DESKTOP_ID | GAMEPAD_ID | XBOX_ID) {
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
    let (base, patch) = match xbox::profile_patch(db, id)? {
        Some(patch) => (
            if base == GAMEPAD_ID {
                XBOX_ID.into()
            } else {
                base
            },
            patch,
        ),
        None => (base, decode(&json)?),
    };
    Ok(PresetRow {
        name,
        base,
        patch,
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
    let row = raw_row(db, id)?;
    resolve(db, &row.base)?.0.apply(&patch)?;
    let mode = validate_mode(db, id, allow)?;
    let mut patch = patch;
    let actions = Scope::named(id, &row.base).project(&mut patch, mode, &row.patch);
    let mut candidate = &patch;
    let placeholder = LayoutPatch::default();
    if mode == OutputMode::MappedXbox {
        xbox::save_profile(&tx, id, &patch)?;
        candidate = &placeholder;
    }
    let changed = tx.execute(
        "UPDATE wdeck_layout_presets SET patch=?2,revision=revision+1 WHERE id=?1 AND revision=?3",
        params![id, encode(candidate)?, expected],
    )?;
    if changed != 1 {
        return Err(LayoutError::Changed);
    }
    actions.save(&tx, expected.checked_add(1).ok_or(LayoutError::Changed)?)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn lineage(db: &Connection, id: &str) -> Result<Vec<(String, i64)>> {
    let mut lineage = Vec::new();
    let mut current = id.to_owned();
    for _ in 0..=MAX_ANCESTORS {
        if matches!(
            current.as_str(),
            DESKTOP_ID | GAMEPAD_ID | XBOX_ID | VN_EXAMPLE_ID
        ) {
            lineage.push((current, 0));
            return Ok(lineage);
        }
        let parent = row(db, &current)?;
        lineage.push((current, parent.revision));
        current = parent.base;
    }
    Err(LayoutError::TooMany)
}

pub(crate) fn resolve(db: &Connection, id: &str) -> Result<(LayoutPreset, String)> {
    let layout = resolve_layout(db, id)?;
    Ok((layout.preset, layout.name))
}

fn resolve_layout(db: &Connection, id: &str) -> Result<ResolvedLayout> {
    let mut layout = resolve_layout_unscaled(db, id)?;
    if layout.preset.mode.game_mappings() {
        let speed = Speed::resolve(db, id)?;
        speed.apply(&mut layout.preset.value);
        layout.speed = Some(speed);
    }
    Ok(layout)
}

fn resolve_layout_unscaled(db: &Connection, id: &str) -> Result<ResolvedLayout> {
    let mut current = id.to_owned();
    let mut visited = BTreeSet::new();
    let mut layers = Vec::new();
    for _ in 0..=MAX_ANCESTORS {
        let builtin_preset = match current.as_str() {
            DESKTOP_ID => Preset::desktop(),
            GAMEPAD_ID => Preset::gamepad(),
            XBOX_ID => Preset::mapped_xbox(),
            _ => {
                if !visited.insert(current.clone()) {
                    return Err(LayoutError::Database);
                }
                let row = row(db, &current)?;
                layers.push((row.name, row.patch));
                current = row.base;
                continue;
            }
        };
        let mut preset = shortcuts::builtin(db, builtin_preset)?;
        for (_, patch) in layers.iter().rev() {
            preset.preset_fn_keys.extend(patch.fn_keys());
            preset = preset.apply(patch)?;
        }
        let builtin = builtin_name(&current);
        let name = layers
            .first()
            .map_or_else(|| builtin.to_owned(), |(name, _)| name.clone());
        return Ok(ResolvedLayout {
            speed: None,
            preset,
            name,
            builtin,
            layers,
            owner_patch: LayoutPatch::default(),
            temporary_patch: LayoutPatch::default(),
        });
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
    match id {
        GAMEPAD_ID => "标准手柄",
        XBOX_ID => XBOX_NAME,
        _ => "桌面键鼠",
    }
}

pub(crate) fn owner_id(owner: &str) -> Result<String> {
    let uuid = Uuid::parse_str(owner).map_err(|_| LayoutError::InvalidOwner)?;
    if uuid.is_nil() {
        return Err(LayoutError::InvalidOwner);
    }
    Ok(uuid.to_string())
}

pub(crate) fn normalize_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > 64
        || name.chars().any(|char| {
            char.is_control() || matches!(char, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        || [DESKTOP_ID, GAMEPAD_ID, XBOX_ID, xbox::GAME_XBOX_ID]
            .contains(&name.to_ascii_lowercase().as_str())
        || name == builtin_name(DESKTOP_ID)
        || name == builtin_name(GAMEPAD_ID)
        || name == XBOX_NAME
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
