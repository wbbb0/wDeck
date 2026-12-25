use crate::{store, LayoutError, LayoutPatch, Result};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use wdeck_input::{
    Axis, AxisCalibration, Binding, Button, DeviceInfo, InputCommand, InputEvent, Key, MouseButton,
    OutputMode, Preset, StickConfig, StickMode,
};
use wdeck_protocol::{Field, Page, Style};

mod sensitivity;
mod views;

#[derive(Clone, Debug, Default)]
pub struct LayoutEffect {
    pub page: Option<Page>,
    pub commands: Vec<InputCommand>,
    /// The caller should restore the page that opened layout management.
    pub back: bool,
    /// Recompute the effective preset for the caller's confirmed foreground installation.
    pub changed: bool,
    /// A speed-only edit never changes a game card or association.
    pub speed_changed: bool,
    pub launch: Option<String>,
}

pub struct LayoutSummary {
    pub name: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
enum View {
    Closed,
    Main,
    Launch,
    NewLayout,
    Effective,
    Library,
    Preset(String),
    Sensitivity(Option<String>),
    SystemSpeed,
    Copy(String),
    Rename(String),
    Delete(String),
    Editor,
    Button(Button),
    Stick(bool),
    Devices,
    Test(u64),
    Calibration(u64, Axis),
}

#[derive(Clone)]
enum EditTarget {
    New(String),
    Named(String),
    Owner(String),
    Temporary(Option<String>),
}

#[derive(Clone)]
struct Draft {
    target: EditTarget,
    title: String,
    lower: Preset,
    patch: LayoutPatch,
    revision: i64,
}

#[derive(Clone)]
enum Action {
    Open(View),
    Speed,
    Select(Vec<Option<String>>),
    SelectBase(Vec<String>),
    NewName,
    Launch,
    Back,
    Association(Vec<Option<String>>),
    Copy(String),
    Rename(String),
    Delete(String),
    Edit(EditTarget),
    Save,
    ClearTemporary,
    Binding(Button, Option<Binding>),
    Keys(Button),
    StickMode(bool, Vec<StickMode>),
    StickValue(bool, &'static str),
    StickReset(bool),
    TriggerValue(bool),
    TriggerReset,
    Observe(u64),
    Calibration(Axis),
    SampleCenter,
    InvertCalibration,
    ApplyCalibration,
}

struct Model {
    page: Page,
    actions: BTreeMap<String, Action>,
}

impl Model {
    fn page(id: &str, title: impl Into<String>) -> Self {
        Self {
            page: Page::new(id, title),
            actions: BTreeMap::new(),
        }
    }
    fn add(&mut self, field: Field, action: Action) {
        self.actions.insert(field.key.clone(), action);
        self.page.push(field);
    }
    fn button(&mut self, key: &str, label: impl Into<String>, action: Action) {
        self.add(Field::new(key, label).action(), action);
    }
}

#[derive(Default)]
struct Live {
    buttons: BTreeMap<Button, bool>,
    axes: BTreeMap<Axis, (i32, f32)>,
    last_publish: Option<Instant>,
    preset: Option<Preset>,
}

#[derive(Default)]
struct Sample {
    center: Option<i32>,
    minimum: Option<i32>,
    maximum: Option<i32>,
    invert: bool,
}

impl Sample {
    fn record(&mut self, raw: i32) {
        if self.center.is_none() {
            return;
        }
        self.minimum = Some(self.minimum.map_or(raw, |min| min.min(raw)));
        self.maximum = Some(self.maximum.map_or(raw, |max| max.max(raw)));
    }

    fn calibration(&self, axis: Axis) -> Result<AxisCalibration> {
        let missing = LayoutError::Calibration;
        let (minimum, center, maximum) = (
            self.minimum.ok_or(missing)?,
            self.center.ok_or(missing)?,
            self.maximum.ok_or(missing)?,
        );
        let invert = if axis.trigger() {
            let midpoint = (i64::from(minimum) + i64::from(maximum)) / 2;
            (i64::from(center) > midpoint) != self.invert
        } else {
            self.invert
        };
        let calibration = AxisCalibration {
            minimum,
            center,
            maximum,
            invert,
        };
        if i64::from(maximum) - i64::from(minimum) < 8 || !calibration.valid(axis) {
            return Err(missing);
        }
        Ok(calibration)
    }
}

pub struct Layouts {
    allow_virtual_gamepad: bool,
    native: bool,
    selected: Option<String>,
    base: String,
    owner: Option<String>,
    view: View,
    active: Option<Model>,
    revision: u64,
    draft: Option<Draft>,
    temporary: BTreeMap<Option<String>, store::ModePatches>,
    devices: BTreeMap<u64, DeviceInfo>,
    observed: Option<u64>,
    live: Live,
    sample: Sample,
}

impl Default for Layouts {
    fn default() -> Self {
        Self::new(false)
    }
}

impl Layouts {
    pub fn new(allow_virtual_gamepad: bool) -> Self {
        Self {
            allow_virtual_gamepad,
            native: false,
            selected: None,
            base: store::DESKTOP_ID.into(),
            owner: None,
            view: View::Closed,
            active: None,
            revision: 0,
            draft: None,
            temporary: BTreeMap::new(),
            devices: BTreeMap::new(),
            observed: None,
            live: Live::default(),
            sample: Sample::default(),
        }
    }

    pub fn with_native(mut self, enabled: bool) -> Self {
        self.native = enabled;
        self
    }
    pub fn needs_choice(&self, db: &Connection, owner: &str) -> Result<bool> {
        let owner = store::owner_id(owner)?;
        Ok(store::choice(db, &owner)?.is_none() && store::assigned_id(db, Some(&owner))?.is_none())
    }
    pub fn open_launch(&mut self, db: &Connection, owner: &str) -> Result<LayoutEffect> {
        let owner = store::owner_id(owner)?;
        let mut effect = self.close();
        self.owner = Some(owner);
        self.view = View::Launch;
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }

    pub fn preset(&self, db: &Connection, owner: Option<&str>) -> Result<Preset> {
        Ok(self.resolved(db, owner)?.1.preset)
    }

    pub fn summary(&self, db: &Connection, owner: Option<&str>) -> Result<LayoutSummary> {
        let (selection, layout) = self.resolved(db, owner)?;
        Ok(views::summary(selection, &layout))
    }

    fn resolved(
        &self,
        db: &Connection,
        owner: Option<&str>,
    ) -> Result<(store::Selection, store::ResolvedLayout)> {
        let owner = owner.map(store::owner_id).transpose()?;
        if self.native
            && owner
                .as_ref()
                .map(|id| store::choice(db, id))
                .transpose()?
                .flatten()
                == Some(true)
        {
            return Ok((
                store::Selection::Installation,
                store::ResolvedLayout {
                    speed: None,
                    name: store::XBOX_NAME.to_owned(),
                    preset: Preset::native(),
                    builtin: store::XBOX_NAME,
                    layers: vec![],
                    temporary_patch: LayoutPatch::default(),
                    owner_patch: LayoutPatch::default(),
                },
            ));
        }
        let (selection, mut layout) =
            store::configured(db, owner.as_deref(), self.allow_virtual_gamepad)?;
        if let Some(patches) = self.temporary.get(&owner) {
            layout.temporary_patch = patches.for_mode(layout.preset.mode).clone();
            layout.preset = layout.temporary_patch.apply(layout.preset)?;
            if let Some(speed) = layout.speed {
                speed.apply(&mut layout.preset);
            }
        }
        Ok((selection, layout))
    }

    pub fn name(&self, db: &Connection, owner: Option<&str>) -> Result<String> {
        Ok(self.resolved(db, owner)?.1.name)
    }

    pub fn clear_temporary(&mut self, owner: Option<&str>) -> Result<bool> {
        let owner = owner.map(store::owner_id).transpose()?;
        Ok(self.temporary.remove(&owner).is_some())
    }

    pub fn open(&mut self, db: &Connection, owner: Option<&str>) -> Result<LayoutEffect> {
        let owner = owner.map(store::owner_id).transpose()?;
        let mut effect = self.close();
        self.owner = owner;
        self.view = View::Main;
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }

    pub fn close(&mut self) -> LayoutEffect {
        self.view = View::Closed;
        self.selected = None;
        self.base = store::DESKTOP_ID.into();
        self.active = None;
        self.draft = None;
        self.sample = Sample::default();
        let mut effect = LayoutEffect::default();
        if self.observed.take().is_some() {
            effect.commands.push(InputCommand::ObserveDevice(None));
        }
        effect
    }

    pub fn edit(
        &mut self,
        db: &Connection,
        revision: u64,
        key: &str,
        value: &str,
    ) -> Result<LayoutEffect> {
        let model = self.active.as_ref().ok_or(LayoutError::Changed)?;
        if !model.page.accepts(revision, key, value) {
            return Err(LayoutError::Changed);
        }
        // Preserve the identity of a slider while its value changes. The session
        // still validates the fresh wire revision and the full range contract.
        let adjusting = model
            .page
            .field(key)
            .is_some_and(|field| matches!(field.control, wdeck_protocol::Control::Range { .. }));
        let action = model
            .actions
            .get(key)
            .cloned()
            .ok_or(LayoutError::InvalidBinding)?;
        let mut effect = LayoutEffect::default();
        match action {
            Action::Open(view) => self.view = view,
            Action::Speed => {
                self.change_speed(db, key, value)?;
                effect.speed_changed = true;
            }
            Action::Back => return self.back(db),
            Action::Association(choices) => {
                let selection = choice(&choices, value)?;
                store::select(
                    db,
                    self.owner.as_deref(),
                    selection.as_deref(),
                    self.allow_virtual_gamepad,
                    self.native,
                )?;
                effect.changed = true;
            }
            Action::Select(ids) => self.selected = choice(&ids, value)?.clone(),
            Action::SelectBase(ids) => self.base = choice(&ids, value)?.clone(),
            Action::NewName => {
                let title = store::normalize_name(value)?;
                let (lower, patch) = if self.base == store::VN_EXAMPLE_ID {
                    (Preset::desktop(), store::vn_example())
                } else {
                    (store::resolve(db, &self.base)?.0, LayoutPatch::default())
                };
                if store::list(db, false)?
                    .iter()
                    .any(|p| p.name.to_lowercase() == title.to_lowercase())
                {
                    return Err(LayoutError::DuplicateName);
                }
                self.draft = Some(Draft {
                    target: EditTarget::New(self.base.clone()),
                    title,
                    lower,
                    patch,
                    revision: 0,
                });
                self.view = View::Editor;
            }
            Action::Launch => {
                let id = self.owner.clone().ok_or(LayoutError::InvalidOwner)?;
                store::select(
                    db,
                    Some(&id),
                    self.selected.as_deref(),
                    self.allow_virtual_gamepad,
                    self.native,
                )?;
                effect = self.close();
                effect.changed = true;
                effect.back = true;
                effect.launch = Some(id);
                return Ok(effect);
            }
            Action::Copy(source) => {
                let id = store::copy(db, &source, value, self.allow_virtual_gamepad)?;
                self.view = View::Preset(id);
            }
            Action::Rename(id) => {
                store::rename(db, &id, value)?;
                self.view = View::Preset(id);
                effect.changed = true;
            }
            Action::Delete(id) => {
                store::delete(db, &id)?;
                self.view = View::Library;
            }
            Action::Edit(target) => self.begin_edit(db, target)?,
            Action::Save => {
                self.save_draft(db)?;
                effect.changed = true;
            }
            Action::ClearTemporary => {
                effect.changed = self.temporary.remove(&self.owner).is_some();
            }
            Action::Binding(button, binding) => {
                self.change_patch(|patch, _| set_binding(patch, button, binding))?;
                self.view = View::Editor;
            }
            Action::Keys(button) => {
                let binding = parse_keys(value)?;
                self.change_patch(|patch, _| set_binding(patch, button, Some(binding)))?;
                self.view = View::Editor;
            }
            Action::StickMode(right, choices) => {
                let mode = *choice(&choices, value)?;
                self.change_patch(|patch, _| {
                    *stick_patch(patch, right) = Some(StickConfig::for_mode(mode))
                })?;
            }
            Action::StickValue(right, field) => {
                self.change_patch(|patch, effective| {
                    let mut stick = if right {
                        effective.right_stick
                    } else {
                        effective.left_stick
                    };
                    match field {
                        "deadzone" => stick.deadzone = value.parse::<f32>().unwrap_or(-1.0) / 100.0,
                        "hysteresis" => {
                            stick.hysteresis = value.parse::<f32>().unwrap_or(-1.0) / 100.0
                        }
                        "speed" => stick.speed = value.parse::<f32>().unwrap_or(-1.0),
                        "exponent" => stick.exponent = value.parse::<f32>().unwrap_or(-1.0) / 100.0,
                        "invert" => stick.invert_y = value == "true",
                        _ => {}
                    }
                    *stick_patch(patch, right) = Some(stick);
                })?;
            }
            Action::StickReset(right) => {
                self.change_patch(|patch, _| *stick_patch(patch, right) = None)?
            }
            Action::TriggerValue(press) => {
                let value = value
                    .parse::<u8>()
                    .map_err(|_| LayoutError::InvalidBinding)?;
                self.change_patch(|patch, effective| {
                    let mut triggers = effective.triggers;
                    if press {
                        triggers.press = f32::from(value) / 100.0;
                    } else {
                        triggers.release = f32::from(value) / 100.0;
                    }
                    patch.triggers = Some(triggers);
                })?;
            }
            Action::TriggerReset => self.change_patch(|patch, _| patch.triggers = None)?,
            Action::Observe(device) => {
                if !self.devices.contains_key(&device) {
                    return Err(LayoutError::Missing);
                }
                let preset = self.preset(db, self.owner.as_deref())?;
                self.observed = Some(device);
                self.live = Live {
                    preset: Some(preset),
                    ..Live::default()
                };
                self.view = View::Test(device);
                effect
                    .commands
                    .push(InputCommand::ObserveDevice(Some(device)));
            }
            Action::Calibration(axis) => {
                let device = self.observed.ok_or(LayoutError::Missing)?;
                if !self
                    .devices
                    .get(&device)
                    .is_some_and(|device| device.axes.contains(&axis))
                {
                    return Err(LayoutError::Missing);
                }
                self.sample = Sample::default();
                self.view = View::Calibration(device, axis);
            }
            Action::SampleCenter => {
                let View::Calibration(_, axis) = self.view else {
                    return Err(LayoutError::Changed);
                };
                let (raw, _) = self.live.axes.get(&axis).ok_or(LayoutError::Calibration)?;
                self.sample = Sample {
                    center: Some(*raw),
                    minimum: Some(*raw),
                    maximum: Some(*raw),
                    invert: self.sample.invert,
                };
            }
            Action::InvertCalibration => self.sample.invert = value == "true",
            Action::ApplyCalibration => {
                let View::Calibration(device, axis) = self.view else {
                    return Err(LayoutError::Changed);
                };
                let calibration = self.sample.calibration(axis)?;
                store::save_calibration(
                    db,
                    self.devices.get(&device).ok_or(LayoutError::Missing)?,
                    axis,
                    calibration,
                )?;
                self.observed = None;
                self.view = View::Devices;
                self.sample = Sample::default();
                effect.commands.push(InputCommand::ObserveDevice(None));
                effect.commands.push(InputCommand::SetCalibration {
                    device,
                    axis,
                    calibration,
                });
            }
        }
        effect.page = self.publish(db, adjusting)?.page;
        Ok(effect)
    }

    pub fn back(&mut self, db: &Connection) -> Result<LayoutEffect> {
        let mut effect = LayoutEffect::default();
        self.view = match &self.view {
            View::NewLayout => View::Launch,
            View::Sensitivity(Some(id)) => View::Preset(id.clone()),
            View::Sensitivity(None) => View::Main,
            View::SystemSpeed | View::Closed | View::Main | View::Launch => {
                effect = self.close();
                effect.back = true;
                return Ok(effect);
            }
            View::Effective | View::Library | View::Devices => View::Main,
            View::Preset(_) => View::Library,
            View::Copy(id) | View::Rename(id) | View::Delete(id) => View::Preset(id.clone()),
            View::Editor => self.draft.take().map_or(View::Main, |draft| {
                if matches!(draft.target, EditTarget::New(_)) {
                    View::NewLayout
                } else if let EditTarget::Named(id) = draft.target {
                    View::Preset(id)
                } else {
                    View::Main
                }
            }),
            View::Button(_) | View::Stick(_) => View::Editor,
            View::Test(_) => {
                self.observed = None;
                effect.commands.push(InputCommand::ObserveDevice(None));
                View::Devices
            }
            View::Calibration(device, _) => {
                self.sample = Sample::default();
                View::Test(*device)
            }
        };
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }

    pub fn event(&mut self, db: &Connection, event: &InputEvent) -> Result<LayoutEffect> {
        match event {
            InputEvent::DeviceAdded(device) => {
                if self.devices.len() < 32 || self.devices.contains_key(&device.id) {
                    self.devices.insert(device.id, device.clone());
                }
                if matches!(self.view, View::Devices) {
                    return self.publish(db, false);
                }
            }
            InputEvent::DeviceRemoved { device } => {
                self.devices.remove(device);
                if self.observed == Some(*device) {
                    self.observed = None;
                    self.sample = Sample::default();
                    self.view = View::Devices;
                    let mut effect = self.publish(db, false)?;
                    effect.commands.push(InputCommand::ObserveDevice(None));
                    return Ok(effect);
                }
                if matches!(self.view, View::Devices) {
                    return self.publish(db, false);
                }
            }
            InputEvent::PhysicalButton {
                device,
                button,
                pressed,
            } if self.observed == Some(*device) => {
                self.live.buttons.insert(*button, *pressed);
                if matches!(self.view, View::Test(_)) {
                    return self.publish(db, true);
                }
            }
            InputEvent::PhysicalAxis {
                device,
                axis,
                raw,
                normalized,
            } if self.observed == Some(*device) => {
                if !normalized.is_finite() {
                    return Ok(LayoutEffect::default());
                }
                self.live.axes.insert(*axis, (*raw, *normalized));
                let mut ready = false;
                if matches!(self.view, View::Calibration(_, target) if target == *axis) {
                    let previously_ready = self.sample.calibration(*axis).is_ok();
                    self.sample.record(*raw);
                    ready = !previously_ready && self.sample.calibration(*axis).is_ok();
                }
                let now = Instant::now();
                if ready
                    || self
                        .live
                        .last_publish
                        .is_none_or(|time| now.duration_since(time) >= Duration::from_millis(80))
                {
                    self.live.last_publish = Some(now);
                    return self.publish(db, true);
                }
            }
            _ => {}
        }
        Ok(LayoutEffect::default())
    }

    fn begin_edit(&mut self, db: &Connection, target: EditTarget) -> Result<()> {
        let (title, lower, patch, revision) = match &target {
            EditTarget::New(_) => return Err(LayoutError::Changed),
            EditTarget::Named(id) => {
                let row = store::row(db, id)?;
                let lower = store::resolve(db, &row.base)?.0;
                (row.name, lower, row.patch, row.revision)
            }
            EditTarget::Owner(owner) => {
                let row = store::owner_row(db, owner)?;
                let lower = store::effective_base(db, Some(owner), self.allow_virtual_gamepad)?;
                let patch = row.patches.for_mode(lower.mode).clone();
                ("游戏布局覆盖".into(), lower, patch, row.revision)
            }
            EditTarget::Temporary(owner) => {
                let lower =
                    store::preset_with_gamepad(db, owner.as_deref(), self.allow_virtual_gamepad)?;
                let patch = self
                    .temporary
                    .get(owner)
                    .map(|overrides| overrides.for_mode(lower.mode).clone())
                    .unwrap_or_default();
                ("本次布局覆盖".into(), lower, patch, 0)
            }
        };
        if lower.mode == OutputMode::Gamepad && !self.allow_virtual_gamepad {
            return Err(LayoutError::GamepadUnavailable);
        }
        self.draft = Some(Draft {
            target,
            title,
            lower,
            patch,
            revision,
        });
        self.view = View::Editor;
        Ok(())
    }

    fn change_patch(&mut self, change: impl FnOnce(&mut LayoutPatch, &Preset)) -> Result<()> {
        let draft = self.draft.as_mut().ok_or(LayoutError::Changed)?;
        let mut candidate = draft.patch.clone();
        change(&mut candidate, &draft.patch.apply(draft.lower.clone())?);
        candidate.apply(draft.lower.clone())?;
        draft.patch = candidate;
        Ok(())
    }

    fn save_draft(&mut self, db: &Connection) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        let target = match &draft.target {
            EditTarget::New(source) => {
                self.selected = Some(store::create(
                    db,
                    source,
                    &draft.title,
                    false,
                    Some(&draft.patch),
                )?);
                View::Launch
            }
            EditTarget::Named(id) => {
                store::put_preset_patch(
                    db,
                    id,
                    draft.patch.clone(),
                    draft.revision,
                    self.allow_virtual_gamepad,
                )?;
                View::Preset(id.clone())
            }
            EditTarget::Owner(owner) => {
                store::put_owner_patch(
                    db,
                    owner,
                    draft.lower.mode,
                    draft.patch.clone(),
                    draft.revision,
                    self.allow_virtual_gamepad,
                )?;
                View::Main
            }
            EditTarget::Temporary(owner) => {
                let current =
                    store::preset_with_gamepad(db, owner.as_deref(), self.allow_virtual_gamepad)?;
                if current.mode != draft.lower.mode {
                    return Err(LayoutError::Changed);
                }
                draft.patch.apply(current)?;
                self.temporary
                    .entry(owner.clone())
                    .or_default()
                    .set(draft.lower.mode, draft.patch.clone());
                View::Main
            }
        };
        self.draft = None;
        self.view = target;
        Ok(())
    }
}

fn choice<'a, T>(choices: &'a [T], input: &str) -> Result<&'a T> {
    input
        .parse::<usize>()
        .ok()
        .and_then(|index| choices.get(index))
        .ok_or(LayoutError::InvalidBinding)
}

fn set_binding(patch: &mut LayoutPatch, button: Button, value: Option<Binding>) {
    if let Some(value) = value {
        patch.bindings.insert(button, value);
    } else {
        patch.bindings.remove(&button);
    }
}

fn stick_patch(patch: &mut LayoutPatch, right: bool) -> &mut Option<StickConfig> {
    if right {
        &mut patch.right_stick
    } else {
        &mut patch.left_stick
    }
}

fn parse_keys(input: &str) -> Result<Binding> {
    let mut keys = Vec::new();
    for token in input.split('+') {
        let token = token.trim();
        let key = match token.to_ascii_lowercase().as_str() {
            "esc" => Some(Key::Escape),
            "ctrl" => Some(Key::Control),
            "return" => Some(Key::Enter),
            "pgup" => Some(Key::PageUp),
            "pgdn" => Some(Key::PageDown),
            _ => Key::ALL.iter().copied().find(|key| {
                format!("{key:?}").eq_ignore_ascii_case(token)
                    || format!("{key:?}").strip_prefix("Num") == Some(token)
            }),
        }
        .ok_or(LayoutError::InvalidBinding)?;
        if keys.contains(&key) || keys.len() == Preset::MAX_CHORD_KEYS {
            return Err(LayoutError::InvalidBinding);
        }
        keys.push(key);
    }
    if keys.len() == 1 {
        Ok(Binding::Key { key: keys[0] })
    } else {
        Ok(Binding::Chord { keys })
    }
}
