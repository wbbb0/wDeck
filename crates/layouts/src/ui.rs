use crate::{
    store, BuiltinLayout, Direction, DirectionBinding, LayoutError, LayoutPatch, LayoutSource,
    Result,
};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_input::{
    Axis, AxisCalibration, Binding, Button, DeviceInfo, DeviceSample, InputCommand, InputEvent,
    Key, MouseButton, Observation, OutputMode, Preset, StickConfig, StickMode, StickSide,
    XboxStick,
};
use wdeck_protocol::{DeviceKind, Field, Page, Style};

mod directions;
mod editor;
mod groups;
mod sensitivity;
#[cfg(test)]
mod shortcut_tests;
mod shortcuts;
mod views;

use directions::{DirectionEdit, Instruction};
use editor::BindingTab;
use groups::{BindingSource, ButtonScheme, GroupSource, StickOutput};
use shortcuts::{Applications, Picker};

#[derive(Clone, Debug, Default)]
pub struct LayoutEffect {
    pub page: Option<Page>,
    pub commands: Vec<InputCommand>,
    /// Session attaches its confirmed focus generation after sending any old stop.
    pub start_observation: Option<Observation>,
    /// The caller should restore the page that opened layout management.
    pub back: bool,
    /// Recompute the effective preset for the caller's confirmed foreground installation.
    pub changed: bool,
    /// Global Fn bindings also affect the currently active built-in UI.
    pub shortcuts_changed: bool,
    /// A speed-only edit never changes a game card or association.
    pub speed_changed: bool,
    pub launch: Option<String>,
}

pub struct LayoutSummary {
    pub name: String,
    pub detail: String,
    pub mode: OutputMode,
    pub source: LayoutSource,
}

pub struct RuntimeLayout {
    pub directions: Vec<DirectionBinding>,
    pub preset: Preset,
    pub source: LayoutSource,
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
    EditorOptions,
    Directions,
    Instruction(Instruction),
    DirectionTarget(Instruction),
    Recording(Instruction, Vec<Button>),
    ShortcutKey(Option<Button>),
    Conflict(Button, Button),
    Applications(Picker),
    Reset(MapPart),
    Binding(BindingSource, BindingTab),
    Group(Button, BindingTab),
    Custom(GroupSource, Option<Direction>),
    ConfirmCustom(GroupSource),
    ConfirmXboxArrows(bool),
    ConfirmPointerEdit(BindingSource, BindingTab, Option<Binding>),
    Stick(bool),
    Devices,
    Test(u64),
    Calibration(u64, Axis),
}

#[derive(Clone, Eq, PartialEq)]
enum EditTarget {
    Shortcuts,
    New(String),
    Named(String),
    Owner(String),
    Temporary(Option<String>),
}

#[derive(Clone)]
struct Draft {
    target: EditTarget,
    title: String,
    lower: store::LayoutPreset,
    patch: LayoutPatch,
    original: LayoutPatch,
    // Turning the switch back on before saving restores unsaved custom rows.
    paused_directions: Option<Vec<DirectionBinding>>,
    revision: i64,
    fn_layer: bool,
    stamp: Option<DraftStamp>,
}

#[derive(Clone, Eq, PartialEq)]
struct DraftStamp {
    lineage: Vec<(String, i64)>,
    owner_revision: Option<i64>,
    run: Option<Uuid>,
}

impl Draft {
    fn effective(&self) -> Result<store::LayoutPreset> {
        self.lower.clone().apply(&self.patch)
    }
}

#[derive(Clone, Copy, Debug)]
enum MapPart {
    Button(Button),
    Stick(bool),
}

impl MapPart {
    fn overridden(self, draft: &Draft, effective: &Preset) -> bool {
        match self {
            Self::Button(button) if draft.fn_layer => {
                // Existing layout-only Fn overrides can still be reset to the
                // base layer. An inherited system shortcut is already default.
                if draft.lower.shortcuts.contains_key(&button) {
                    draft.patch.overrides_fn(button)
                } else {
                    effective.fn_bindings.contains_key(&button)
                }
            }
            Self::Button(button) => draft.patch.bindings.contains_key(&button),
            Self::Stick(right) if draft.fn_layer => views::has_fn_stick(effective, right),
            Self::Stick(right) => draft.patch.changes_stick(right, false),
        }
    }

    fn reset(self, patch: &mut LayoutPatch, lower: &Preset, fn_layer: bool) {
        match self {
            Self::Button(button) if fn_layer && patch.overrides_fn(button) => {
                patch.follow_fn(button);
            }
            Self::Button(button) => set_binding(patch, lower, fn_layer, button, None),
            Self::Stick(right) if fn_layer => {
                *fn_stick_patch(patch, right) = fn_stick(lower, right).map(|_| None);
                if right {
                    patch.fn_xbox_right = lower.fn_xbox_sticks[1].map(|_| None);
                } else {
                    patch.fn_xbox_left = lower.fn_xbox_sticks[0].map(|_| None);
                }
                *groups::fn_direction_patch(patch, right) = lower.fn_stick_directions
                    [usize::from(right)]
                .as_ref()
                .map(|_| None);
            }
            Self::Stick(right) => {
                *stick_patch(patch, right) = None;
                if right {
                    patch.xbox_right = None;
                } else {
                    patch.xbox_left = None;
                }
                groups::direction_patch(patch, right).clear();
            }
        }
        if let Self::Stick(right) = self {
            groups::avoid_xbox_stick_collision(patch, lower, right, fn_layer);
        }
    }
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
    ChangeLayer,
    Follow(Button),
    SelectKey(Option<Button>, Button),
    Move(Button, Button, bool),
    ResetShortcuts,
    Review,
    Direction(DirectionEdit),
    PickApplication(shortcuts::PickerSource),
    Application(String),
    FnSource(Vec<Option<Option<Button>>>),
    ConfirmReset(MapPart),
    Binding(BindingSource, Option<Binding>),
    Keys(BindingSource),
    ButtonScheme(Button, ButtonScheme),
    Custom(GroupSource),
    StickMode(bool, Vec<StickOutput>),
    XboxStickTarget(bool),
    XboxStickAdjusted(bool),
    XboxArrows(bool),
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
    fn menu(id: &str, title: impl Into<String>) -> Self {
        let mut model = Self::page(id, title);
        model.page.style = Style::Menu;
        model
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
    preset: Option<store::LayoutPreset>,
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

// Only domain state can survive a change of owner. Rebuild actions, field
// permits and the device map from current data on every resume.
struct Suspended {
    view: View,
    base: String,
    draft: Option<Draft>,
}

#[derive(Eq, PartialEq)]
enum TextTarget {
    Create(String),
    Copy(String),
    Rename(String),
    Binding(EditTarget, BindingSource, bool),
}

struct TextEditor {
    owner: Option<String>,
    target: TextTarget,
    generation: u64,
}

pub struct Layouts {
    applications: std::sync::Arc<Applications>,
    text_editor: Option<TextEditor>,
    suspended: BTreeMap<Option<String>, Suspended>,
    allow_virtual_gamepad: bool,
    native: bool,
    device: DeviceKind,
    launching: bool,
    selected: Option<String>,
    base: String,
    owner: Option<String>,
    view: View,
    active: Option<Model>,
    revision: u64,
    draft: Option<Draft>,
    temporary: BTreeMap<Option<String>, store::ModePatches>,
    xbox_runs: BTreeMap<String, Uuid>,
    xbox_temporary: BTreeMap<Uuid, LayoutPatch>,
    devices: BTreeMap<u64, DeviceInfo>,
    observed: Option<Observation>,
    observation_generation: u64,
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
            applications: Default::default(),
            text_editor: None,
            suspended: BTreeMap::new(),
            allow_virtual_gamepad,
            native: false,
            device: DeviceKind::default(),
            launching: false,
            selected: None,
            base: store::DESKTOP_ID.into(),
            owner: None,
            view: View::Closed,
            active: None,
            revision: 0,
            draft: None,
            temporary: BTreeMap::new(),
            xbox_runs: BTreeMap::new(),
            xbox_temporary: BTreeMap::new(),
            devices: BTreeMap::new(),
            observed: None,
            observation_generation: 0,
            live: Live::default(),
            sample: Sample::default(),
        }
    }

    pub fn with_native(mut self, enabled: bool) -> Self {
        self.native = enabled;
        self
    }
    pub fn with_device(mut self, device: DeviceKind) -> Self {
        self.device = device;
        self
    }
    pub fn system_keys(&self) -> wdeck_input::SystemKeys {
        crate::system_keys(self.device)
    }
    fn button_binding(&self, preset: &Preset, button: Button, layer: bool) -> Binding {
        self.system_keys()
            .default_action(button, Some((preset, layer)))
            .map_or_else(
                || preset.binding_for_layer(button, layer),
                |action| Binding::System { action },
            )
    }
    pub fn needs_choice(&self, db: &Connection, owner: &str) -> Result<bool> {
        let owner = store::owner_id(owner)?;
        Ok(store::choice(db, &owner)?.is_none() && store::assigned_id(db, Some(&owner))?.is_none())
    }
    pub fn open_launch(&mut self, db: &Connection, owner: &str) -> Result<LayoutEffect> {
        let owner = store::owner_id(owner)?;
        let mut effect = self.suspend();
        self.owner = Some(owner);
        self.launching = true;
        self.view = View::Launch;
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }

    pub fn selected_xbox(&self, db: &Connection, owner: &str) -> Result<bool> {
        Ok(store::choice(db, owner)? == Some(true))
    }

    pub fn set_xbox_run(&mut self, owner: &str, run: Option<Uuid>) {
        let previous = match run {
            Some(run) => self.xbox_runs.insert(owner.into(), run),
            None => self.xbox_runs.remove(owner),
        };
        if let Some(old) = previous.filter(|old| Some(*old) != run) {
            self.xbox_temporary.remove(&old);
        }
    }

    fn xbox_run(&self, owner: &str) -> Option<Uuid> {
        self.xbox_runs.get(owner).copied()
    }

    pub fn xbox_temporary_run(&self, owner: &str) -> Option<Uuid> {
        self.xbox_run(owner)
            .filter(|run| self.xbox_temporary.contains_key(run))
    }

    pub fn preset(&self, db: &Connection, owner: Option<&str>) -> Result<Preset> {
        Ok(self.runtime(db, owner, None)?.preset)
    }

    pub fn runtime(
        &self,
        db: &Connection,
        owner: Option<&str>,
        manual: Option<BuiltinLayout>,
    ) -> Result<RuntimeLayout> {
        if let Some(builtin) = manual {
            return Ok(RuntimeLayout {
                directions: crate::default_directions(),
                preset: builtin.preset(db)?,
                source: LayoutSource::Manual(builtin),
            });
        }
        let (source, layout) = self.resolved(db, owner)?;
        Ok(RuntimeLayout {
            directions: layout.preset.directions,
            preset: layout.preset.value,
            source,
        })
    }

    pub fn summary(&self, db: &Connection, owner: Option<&str>) -> Result<LayoutSummary> {
        let (selection, layout) = self.resolved(db, owner)?;
        Ok(views::summary(selection, &layout))
    }

    fn resolved(
        &self,
        db: &Connection,
        owner: Option<&str>,
    ) -> Result<(LayoutSource, store::ResolvedLayout)> {
        let owner = owner.map(store::owner_id).transpose()?;
        if let Some(owner) = owner.as_deref() {
            if self.native && self.selected_xbox(db, owner)? {
                let mut layout = store::xbox::configured(db, owner)?;
                let mut source = LayoutSource::Installation;
                if let Some((run, patch)) = self
                    .xbox_run(owner)
                    .and_then(|run| self.xbox_temporary.get_key_value(&run))
                {
                    layout.temporary_patch = patch.clone();
                    layout.preset = layout.preset.apply(patch)?;
                    if let Some(speed) = layout.speed {
                        speed.apply(&mut layout.preset.value);
                    }
                    source = LayoutSource::XboxRun(*run);
                }
                return Ok((source, layout));
            }
        }
        let (selection, mut layout) =
            store::configured(db, owner.as_deref(), self.allow_virtual_gamepad)?;
        if let Some(patches) = self.temporary.get(&owner) {
            layout.temporary_patch = patches.for_mode(layout.preset.mode).clone();
            layout.preset = layout.preset.apply(&layout.temporary_patch)?;
            if let Some(speed) = layout.speed {
                speed.apply(&mut layout.preset.value);
            }
        }
        Ok((selection, layout))
    }

    pub fn name(&self, db: &Connection, owner: Option<&str>) -> Result<String> {
        Ok(self.resolved(db, owner)?.1.name)
    }

    pub fn clear_temporary(&mut self, owner: Option<&str>) -> Result<bool> {
        let owner = owner.map(store::owner_id).transpose()?;
        // A desktop run may have no Xbox token. Expire its authorization
        // even if it exited before any temporary changes had been saved.
        let target = EditTarget::Temporary(owner.clone());
        if let Some(draft) = self.draft.as_mut().filter(|d| d.target == target) {
            draft.stamp = None;
            self.active = None;
            self.text_editor = None;
            self.view = View::Editor;
        }
        if let Some(saved) = self.suspended.get_mut(&owner) {
            if let Some(draft) = saved.draft.as_mut().filter(|d| d.target == target) {
                draft.stamp = None;
                saved.view = View::Editor;
            }
        }
        Ok(self.temporary.remove(&owner).is_some())
    }

    /// Explicitly start this owner over. Normal foreground changes use resume.
    pub fn open(&mut self, db: &Connection, owner: Option<&str>) -> Result<LayoutEffect> {
        let owner = owner.map(store::owner_id).transpose()?;
        let mut effect = self.suspend();
        self.suspended.remove(&owner);
        self.owner = owner;
        self.view = View::Main;
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }

    fn suspend(&mut self) -> LayoutEffect {
        if !self.launching && !matches!(self.view, View::Closed | View::SystemSpeed | View::Main) {
            // A device must be selected again. Never resume an old confirmation
            // about a shared preset that another context could have changed.
            let view = match std::mem::replace(&mut self.view, View::Closed) {
                View::Test(_) | View::Calibration(..) => View::Devices,
                View::Recording(entry, _) => View::Instruction(entry),
                View::Delete(id) => View::Preset(id),
                View::Applications(mut picker) => {
                    picker.frozen = None;
                    View::Applications(picker)
                }
                view => view,
            };
            self.suspended.insert(
                self.owner.take(),
                Suspended {
                    view,
                    base: std::mem::take(&mut self.base),
                    draft: self.draft.take(),
                },
            );
        }
        self.end_view()
    }

    /// The singleton host has one ordinary editor per live installation, plus
    /// the global editor. A launch selector and the settings shortcut may cover
    /// any one of those editors, even for the very same installation.
    pub fn resume(&mut self, db: &Connection, owner: Option<&str>) -> Result<LayoutEffect> {
        let owner = owner.map(store::owner_id).transpose()?;
        let mut effect = self.suspend();
        self.owner = owner;
        if let Some(saved) = self.suspended.remove(&self.owner) {
            self.view = saved.view;
            self.base = saved.base;
            self.draft = saved.draft;
        } else {
            self.view = View::Main;
        }
        if self
            .draft
            .as_ref()
            .is_some_and(|draft| self.check_draft(db, draft).is_err())
        {
            // Never restore stale action or confirmation permits.
            self.view = View::Editor;
        }
        effect.page = match self.publish(db, false) {
            Ok(out) => out.page,
            Err(LayoutError::Missing | LayoutError::Changed) if self.draft.is_none() => {
                self.view = View::Main;
                self.base = store::DESKTOP_ID.into();
                self.publish(db, false)?.page
            }
            Err(error) => return Err(error),
        };
        Ok(effect)
    }

    pub fn retain_installations(&mut self, owners: impl Iterator<Item = Uuid>) {
        if self.suspended.keys().any(Option::is_some) {
            let live: std::collections::HashSet<_> = owners.collect();
            self.suspended.retain(|owner, _| {
                owner
                    .as_ref()
                    .is_none_or(|id| Uuid::try_parse(id).is_ok_and(|id| live.contains(&id)))
            });
        }
    }

    /// Repainting a covered layout must not re-open it from its root.
    pub fn retained_page(&self, owner: Option<&str>, launching: bool) -> Option<Page> {
        if owner != self.owner.as_deref()
            || self.launching != launching
            || matches!(self.view, View::Closed | View::SystemSpeed)
        {
            return None;
        }
        self.active.as_ref().map(|model| model.page.clone())
    }

    pub fn has_draft(&self) -> bool {
        self.draft.is_some()
            || self.text_editor.is_some()
            || self.suspended.values().any(|saved| saved.draft.is_some())
    }

    /// A modal overlay may cover a draft, but must never leave a hardware
    /// test or calibration recording the buttons used in that overlay.
    pub fn observing_device(&self) -> bool {
        self.observed.is_some()
    }

    fn retire_observation(&mut self) -> LayoutEffect {
        let mut effect = LayoutEffect::default();
        if let Some(old) = self.observed.take() {
            self.live = Live::default();
            self.sample = Sample::default();
            effect.commands.push(InputCommand::StopObservation(old));
        }
        effect
    }

    /// Covering the UI revokes sampling but preserves the draft from before recording.
    pub fn stop_observation(&mut self, db: &Connection) -> Result<LayoutEffect> {
        if self.observed.is_none() {
            return Ok(LayoutEffect::default());
        }
        let mut effect = self.retire_observation();
        match &self.view {
            View::Recording(entry, _) => self.view = View::Instruction(entry.clone()),
            View::Test(_) | View::Calibration(..) => self.view = View::Devices,
            _ => {}
        }
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }

    fn start_observation(&mut self, db: &Connection, device: u64) -> Result<LayoutEffect> {
        if !self.devices.contains_key(&device) {
            return Err(LayoutError::Missing);
        }
        let preset = if matches!(self.view, View::Instruction(_)) {
            None
        } else {
            Some(self.resolved(db, self.owner.as_deref())?.1.preset)
        };
        self.observation_generation = self
            .observation_generation
            .checked_add(1)
            .ok_or(LayoutError::Changed)?;
        let mut effect = self.retire_observation();
        self.live.preset = preset;
        self.observed = Some(Observation {
            device,
            generation: self.observation_generation,
        });
        effect.start_observation = self.observed;
        Ok(effect)
    }

    pub fn close(&mut self) -> LayoutEffect {
        self.text_editor = None;
        self.applications = Default::default();
        self.suspended.clear();
        self.end_view()
    }

    fn end_view(&mut self) -> LayoutEffect {
        self.owner = None;
        self.launching = false;
        self.view = View::Closed;
        self.selected = None;
        self.base = store::DESKTOP_ID.into();
        self.active = None;
        self.draft = None;
        self.retire_observation()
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
            Action::Open(View::Preset(id))
                if matches!(self.view, View::Library) && !value.is_empty() =>
            {
                use wdeck_protocol::ListDrop;
                let before = match ListDrop::parse(value) {
                    Some(ListDrop::Before(key)) => Some(
                        key.strip_prefix("layout.preset.")
                            .ok_or(LayoutError::Changed)?,
                    ),
                    Some(ListDrop::End) => None,
                    _ => return Err(LayoutError::Changed),
                };
                store::reorder(db, self.allow_virtual_gamepad, self.native, &id, before)?;
            }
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
                if let Some(run) = self.owner.as_deref().and_then(|owner| self.xbox_run(owner)) {
                    self.xbox_temporary.remove(&run);
                }
                effect.changed = true;
            }
            Action::Select(ids) => self.selected = choice(&ids, value)?.clone(),
            Action::SelectBase(ids) => self.base = choice(&ids, value)?.clone(),
            Action::NewName => {
                let title = store::normalize_name(value)?;
                let (lower, patch) = if self.base == store::VN_EXAMPLE_ID {
                    (
                        store::resolve(db, store::DESKTOP_ID)?.0,
                        store::vn_example(),
                    )
                } else {
                    (store::resolve(db, &self.base)?.0, LayoutPatch::default())
                };
                if store::library(db, false, self.native, false)?
                    .iter()
                    .any(|p| p.name.to_lowercase() == title.to_lowercase())
                {
                    return Err(LayoutError::DuplicateName);
                }
                let target = EditTarget::New(self.base.clone());
                let stamp = self.draft_stamp(db, &target, lower.mode)?;
                self.draft = Some(Draft {
                    target,
                    title,
                    lower,
                    original: patch.clone(),
                    paused_directions: None,
                    patch,
                    revision: 0,
                    fn_layer: false,
                    stamp: Some(stamp),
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
                effect = self.end_view();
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
                effect.shortcuts_changed = self
                    .draft
                    .as_ref()
                    .is_some_and(|draft| draft.target == EditTarget::Shortcuts);
                self.save_draft(db)?;
                effect.changed = true;
            }
            Action::ClearTemporary => {
                effect.changed = if let Some(owner) = self
                    .owner
                    .as_deref()
                    .filter(|owner| self.selected_xbox(db, owner).unwrap_or(false))
                {
                    self.xbox_run(owner)
                        .and_then(|run| self.xbox_temporary.remove(&run))
                        .is_some()
                } else {
                    self.temporary.remove(&self.owner).is_some()
                };
            }
            Action::Follow(button) => {
                self.change_patch(|patch, _, _, _| {
                    patch.follow_fn(button);
                })?;
                self.view = if let View::Binding(source, _) = self.view {
                    source.back()
                } else {
                    View::Editor
                };
            }
            Action::SelectKey(from, to) => self.select_key(from, to)?,
            Action::Move(from, to, swap) => self.move_shortcut(from, to, swap)?,
            Action::Review => self.review_draft(db)?,
            Action::ResetShortcuts => {
                self.change_patch(|patch, _, _, _| patch.fn_bindings.clear())?
            }
            Action::Direction(edit) => effect = self.edit_direction(db, edit, value)?,
            Action::PickApplication(source) => self.pick_application(source)?,
            Action::Application(id) => self.apply_application(id)?,
            Action::ChangeLayer => {
                let draft = self.draft.as_mut().ok_or(LayoutError::Changed)?;
                draft.fn_layer = !draft.fn_layer;
            }
            Action::FnSource(choices) => {
                let source = *choice(&choices, value)?;
                self.change_patch(|patch, _, _, _| {
                    patch.fn_button = source;
                })?;
            }
            Action::ConfirmReset(part) => {
                self.check_reset_target(db, part)?;
                self.change_patch(|patch, _, lower, fn_layer| part.reset(patch, lower, fn_layer))?;
                self.view = View::Editor;
            }
            Action::Binding(source, binding) => self.change_binding(source, binding)?,
            Action::Keys(source) => self.change_binding(source, Some(parse_keys(value)?))?,
            Action::ButtonScheme(button, scheme) => {
                self.change_button_scheme(button, scheme)?;
                return self.back(db);
            }
            Action::Custom(group) => self.enter_custom(group)?,
            Action::StickMode(right, choices) => {
                self.change_stick_output(right, *choice(&choices, value)?)?;
            }
            Action::XboxStickTarget(right) => self.change_xbox_stick(
                right,
                Some(StickSide::from_right(*choice(&[false, true], value)?)),
            )?,
            Action::XboxStickAdjusted(right) => self.change_xbox_stick(right, None)?,
            Action::XboxArrows(right) => self.change_stick_output(right, StickOutput::Arrows)?,
            Action::StickValue(right, field) => {
                self.change_patch(|patch, effective, _, fn_layer| {
                    let mut stick = effective.stick_for_layer(usize::from(right), fn_layer);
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
                    set_stick(patch, right, fn_layer, stick);
                })?;
            }
            Action::StickReset(right) => {
                self.change_patch(|patch, _, lower, fn_layer| {
                    MapPart::Stick(right).reset(patch, lower, fn_layer);
                })?;
            }
            Action::TriggerValue(press) => {
                let value = value
                    .parse::<u8>()
                    .map_err(|_| LayoutError::InvalidBinding)?;
                self.change_patch(|patch, effective, _, _| {
                    let mut triggers = effective.triggers;
                    if press {
                        triggers.press = f32::from(value) / 100.0;
                    } else {
                        triggers.release = f32::from(value) / 100.0;
                    }
                    patch.triggers = Some(triggers);
                })?;
            }
            Action::TriggerReset => self.change_patch(|patch, _, _, _| patch.triggers = None)?,
            Action::Observe(device) => {
                effect = self.start_observation(db, device)?;
                self.view = View::Test(device);
            }
            Action::Calibration(axis) => {
                let device = self.observed.ok_or(LayoutError::Missing)?.device;
                if !self
                    .devices
                    .get(&device)
                    .is_some_and(|device| device.axes.contains(&axis))
                {
                    return Err(LayoutError::Missing);
                }
                // The test page and calibration page never share queued samples.
                effect = self.start_observation(db, device)?;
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
                effect = self.retire_observation();
                self.view = View::Devices;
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
            View::NewLayout => {
                if self.launching {
                    View::Launch
                } else {
                    View::Library
                }
            }
            View::Sensitivity(Some(id)) => View::Preset(id.clone()),
            View::Sensitivity(None) => View::Main,
            View::SystemSpeed | View::Closed | View::Main | View::Launch => {
                effect = self.end_view();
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
            View::EditorOptions | View::Reset(_) | View::Stick(_) => View::Editor,
            View::Binding(source, _) => source.back(),
            View::ShortcutKey(Some(button)) => {
                View::Binding(BindingSource::Button(*button), BindingTab::System)
            }
            View::ShortcutKey(None) => View::Editor,
            View::Conflict(from, _) => View::ShortcutKey(Some(*from)),
            View::Applications(picker) => picker.source.back(),
            View::Directions => View::EditorOptions,
            View::Instruction(_) => View::Directions,
            View::DirectionTarget(entry) => View::Instruction(entry.clone()),
            View::Recording(..) => return self.stop_observation(db),
            View::Group(button, tab) => View::Binding(BindingSource::Button(*button), *tab),
            View::Custom(group, _) | View::ConfirmCustom(group) => group.back(),
            View::ConfirmXboxArrows(right) => View::Stick(*right),
            View::ConfirmPointerEdit(source, tab, _) => View::Binding(*source, *tab),
            View::Test(_) => return self.stop_observation(db),
            View::Calibration(device, _) => {
                let device = *device;
                effect = self.start_observation(db, device)?;
                View::Test(device)
            }
        };
        effect.page = self.publish(db, false)?.page;
        Ok(effect)
    }

    fn devices_changed(&mut self, db: &Connection) -> Result<LayoutEffect> {
        // DeviceInfo describes an input node. A sibling node can be part
        // of the same physical controller, whose neutral state changed.
        if self.observing_device() {
            return self.stop_observation(db);
        }
        if matches!(self.view, View::Devices | View::Instruction(_))
            || (self.device == DeviceKind::Generic
                && matches!(
                    self.view,
                    View::Editor | View::EditorOptions | View::ShortcutKey(_)
                ))
        {
            return self.publish(db, false);
        }
        Ok(LayoutEffect::default())
    }

    pub fn event(&mut self, db: &Connection, event: &InputEvent) -> Result<LayoutEffect> {
        match event {
            InputEvent::DeviceAdded(device)
                if self.devices.len() < 32 || self.devices.contains_key(&device.id) =>
            {
                self.devices.insert(device.id, device.clone());
                return self.devices_changed(db);
            }
            InputEvent::DeviceRemoved { device } => {
                self.devices.remove(device);
                return self.devices_changed(db);
            }
            InputEvent::ObservationLost(observation) if self.observed == Some(*observation) => {
                return self.stop_observation(db);
            }
            InputEvent::Observed {
                observation,
                sample:
                    DeviceSample::Button {
                        button,
                        pressed: true,
                    },
            } if self.observed == Some(*observation) && self.recording_directions() => {
                return self.record_direction(db, *button);
            }
            InputEvent::Observed {
                observation,
                sample: DeviceSample::Button { button, pressed },
            } if self.observed == Some(*observation) && matches!(self.view, View::Test(_)) => {
                self.live.buttons.insert(*button, *pressed);
                return self.publish(db, true);
            }
            InputEvent::Observed {
                observation,
                sample:
                    DeviceSample::Axis {
                        axis,
                        raw,
                        normalized,
                    },
            } if self.observed == Some(*observation) && !self.recording_directions() => {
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
            EditTarget::Shortcuts => {
                if self.owner.is_some() || self.launching {
                    return Err(LayoutError::Changed);
                }
                let (patch, revision) = store::shortcuts(db)?;
                ("系统快捷键".into(), store::factory(), patch, revision)
            }
            EditTarget::New(_) => return Err(LayoutError::Changed),
            EditTarget::Named(id) => {
                let row = store::row(db, id)?;
                let lower = store::resolve(db, &row.base)?.0;
                (row.name, lower, row.patch, row.revision)
            }
            EditTarget::Owner(owner) if self.selected_xbox(db, owner)? => {
                let (lower, patch, revision) = store::xbox::editor_base(db, owner)?;
                ("Xbox 游戏覆盖".into(), lower, patch, revision)
            }
            EditTarget::Owner(owner) => {
                let row = store::owner_row(db, owner)?;
                let lower = store::effective_base(db, Some(owner), self.allow_virtual_gamepad)?;
                let patch = row.patches.for_mode(lower.mode).clone();
                ("游戏布局覆盖".into(), lower, patch, row.revision)
            }
            EditTarget::Temporary(Some(owner)) if self.selected_xbox(db, owner)? => {
                let run = self
                    .xbox_run(owner)
                    .ok_or(LayoutError::GamepadUnavailable)?;
                let lower = store::xbox::configured(db, owner)?.preset;
                let patch = self.xbox_temporary.get(&run).cloned().unwrap_or_default();
                (
                    "本次 Xbox 覆盖".into(),
                    lower,
                    patch,
                    store::owner_row(db, owner)?.revision,
                )
            }
            EditTarget::Temporary(owner) => {
                let lower = store::configured(db, owner.as_deref(), self.allow_virtual_gamepad)?
                    .1
                    .preset;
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
        let stamp = self.draft_stamp(db, &target, lower.mode)?;
        self.draft = Some(Draft {
            fn_layer: target == EditTarget::Shortcuts,
            target,
            title,
            lower,
            original: patch.clone(),
            paused_directions: None,
            patch,
            revision,
            stamp: Some(stamp),
        });
        self.view = View::Editor;
        Ok(())
    }

    fn draft_stamp(
        &self,
        db: &Connection,
        edit: &EditTarget,
        mode: OutputMode,
    ) -> Result<DraftStamp> {
        let mut owner_revision = None;
        let mut run = None;
        let base = match edit {
            EditTarget::Shortcuts => store::DESKTOP_ID.into(),
            EditTarget::New(base) | EditTarget::Named(base) => base.clone(),
            EditTarget::Owner(owner) | EditTarget::Temporary(Some(owner)) => {
                let xbox = self.selected_xbox(db, owner)?;
                if xbox != (mode == OutputMode::MappedXbox) {
                    return Err(LayoutError::Changed);
                }
                owner_revision = Some(store::owner_row(db, owner)?.revision);
                if matches!(edit, EditTarget::Temporary(_)) {
                    run = self.xbox_run(owner);
                    if xbox && run.is_none() {
                        return Err(LayoutError::Changed);
                    }
                }
                match store::assigned_id(db, Some(owner))? {
                    Some(id) if id == store::xbox::GAME_XBOX_ID => store::XBOX_ID.into(),
                    Some(id) => id,
                    None => store::assigned_id(db, None)?.ok_or(LayoutError::Changed)?,
                }
            }
            EditTarget::Temporary(None) => {
                store::assigned_id(db, None)?.ok_or(LayoutError::Changed)?
            }
        };
        Ok(DraftStamp {
            lineage: store::lineage(db, &base)?,
            owner_revision,
            run,
        })
    }

    fn change_patch(
        &mut self,
        change: impl FnOnce(&mut LayoutPatch, &Preset, &Preset, bool),
    ) -> Result<()> {
        let draft = self.draft.as_mut().ok_or(LayoutError::Changed)?;
        if draft.stamp.is_none() {
            return Err(LayoutError::Changed);
        }
        let mut candidate = draft.patch.clone();
        change(
            &mut candidate,
            &draft.effective()?.value,
            &draft.lower,
            draft.fn_layer,
        );
        candidate.normalize_legacy_down();
        if draft.target == EditTarget::Shortcuts {
            candidate
                .fn_bindings
                .retain(|key, binding| binding.as_ref() != draft.lower.fn_bindings.get(key));
        }
        draft.lower.clone().apply(&candidate)?;
        draft.patch = candidate;
        Ok(())
    }

    fn check_reset_target(&self, db: &Connection, part: MapPart) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        self.check_draft(db, draft)?;
        if !part.overridden(draft, &draft.effective()?.value) {
            return Err(LayoutError::Changed);
        }
        Ok(())
    }

    fn check_draft(&self, db: &Connection, draft: &Draft) -> Result<()> {
        let revision = store::shortcut_revision(db)?;
        if draft.target == EditTarget::Shortcuts {
            return (revision == draft.revision)
                .then_some(())
                .ok_or(LayoutError::Changed);
        }
        if draft.lower.shortcut_revision != revision
            || draft.stamp.as_ref()
                != Some(&self.draft_stamp(db, &draft.target, draft.lower.mode)?)
        {
            return Err(LayoutError::Changed);
        }
        let lower = self.reload_lower(db, draft)?;
        if lower != draft.lower {
            // Speed is resolved separately on publication and output. An edit
            // to it in Settings does not invalidate an otherwise intact draft.
            let mut previous = draft.lower.clone();
            let mut current = lower;
            let speed = crate::speed::Speed::global(db)?;
            speed.apply(&mut previous.value);
            speed.apply(&mut current.value);
            if previous != current {
                return Err(LayoutError::Changed);
            }
        }
        Ok(())
    }

    fn reload_lower(&self, db: &Connection, draft: &Draft) -> Result<store::LayoutPreset> {
        let xbox = draft.lower.mode == OutputMode::MappedXbox;
        let lower = match &draft.target {
            EditTarget::Shortcuts => return Err(LayoutError::Changed),
            EditTarget::New(source) if source == store::VN_EXAMPLE_ID => {
                store::resolve(db, store::DESKTOP_ID)?.0
            }
            EditTarget::New(source) => store::resolve(db, source)?.0,
            EditTarget::Named(id) => store::resolve(db, &store::row(db, id)?.base)?.0,
            EditTarget::Owner(owner) if xbox => store::xbox::editor_base(db, owner)?.0,
            EditTarget::Owner(owner) => {
                store::effective_base(db, Some(owner), self.allow_virtual_gamepad)?
            }
            EditTarget::Temporary(Some(owner)) if xbox => {
                store::xbox::configured(db, owner)?.preset
            }
            EditTarget::Temporary(owner) => {
                store::configured(db, owner.as_deref(), self.allow_virtual_gamepad)?
                    .1
                    .preset
            }
        };
        Ok(lower)
    }

    // Reload only the inherited mapping. Never replace a changed preset,
    // owner override or run with edits originating from an older draft.
    fn review_draft(&mut self, db: &Connection) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        if draft.stamp.as_ref() != Some(&self.draft_stamp(db, &draft.target, draft.lower.mode)?) {
            return Err(LayoutError::Changed);
        }
        let lower = self.reload_lower(db, draft)?;
        lower.clone().apply(&draft.patch)?;
        self.draft.as_mut().ok_or(LayoutError::Changed)?.lower = lower;
        self.view = View::Editor;
        Ok(())
    }

    fn save_draft(&mut self, db: &Connection) -> Result<()> {
        let draft = self.draft.as_ref().ok_or(LayoutError::Changed)?;
        self.check_draft(db, draft)?;
        self.applications.validate_changes(draft)?;
        let target = match &draft.target {
            EditTarget::Shortcuts => {
                store::put_shortcuts(db, &draft.patch, draft.revision)?;
                View::Main
            }
            EditTarget::New(source) => {
                let created = store::create(db, source, &draft.title, false, Some(&draft.patch))?;
                if self.launching {
                    self.selected = Some(created);
                    View::Launch
                } else {
                    self.base = store::DESKTOP_ID.into();
                    View::Library
                }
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
            EditTarget::Owner(owner) if draft.lower.mode == OutputMode::MappedXbox => {
                store::xbox::save_game_override(db, owner, draft.patch.clone(), draft.revision)?;
                View::Main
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
            EditTarget::Temporary(_) if draft.lower.mode == OutputMode::MappedXbox => {
                let run = draft
                    .stamp
                    .as_ref()
                    .and_then(|stamp| stamp.run)
                    .ok_or(LayoutError::Changed)?;
                draft.effective()?;
                if draft.patch == LayoutPatch::default() {
                    self.xbox_temporary.remove(&run);
                } else {
                    self.xbox_temporary.insert(run, draft.patch.clone());
                }
                View::Main
            }
            EditTarget::Temporary(owner) => {
                let current = store::configured(db, owner.as_deref(), self.allow_virtual_gamepad)?
                    .1
                    .preset;
                if current.mode != draft.lower.mode {
                    return Err(LayoutError::Changed);
                }
                current.apply(&draft.patch)?;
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

fn set_binding(
    patch: &mut LayoutPatch,
    lower: &Preset,
    fn_layer: bool,
    button: Button,
    value: Option<Binding>,
) {
    if fn_layer {
        if value.is_some() || lower.fn_bindings.contains_key(&button) {
            patch.fn_bindings.insert(button, value);
        } else {
            patch.follow_fn(button);
        }
    } else if let Some(value) = value {
        patch.bindings.insert(button, value);
    } else {
        patch.bindings.remove(&button);
    }
}

fn fn_stick(preset: &Preset, right: bool) -> Option<StickConfig> {
    if right {
        preset.fn_right_stick
    } else {
        preset.fn_left_stick
    }
}

fn fn_stick_patch(patch: &mut LayoutPatch, right: bool) -> &mut Option<Option<StickConfig>> {
    if right {
        &mut patch.fn_right_stick
    } else {
        &mut patch.fn_left_stick
    }
}

fn set_stick(patch: &mut LayoutPatch, right: bool, fn_layer: bool, stick: StickConfig) {
    if fn_layer {
        *fn_stick_patch(patch, right) = Some(Some(stick));
    } else {
        *stick_patch(patch, right) = Some(stick);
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
