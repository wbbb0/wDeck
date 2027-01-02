use super::*;

const CONTACTS: usize = 32;
const LEGACY: InputOwner = InputOwner {
    layer: InputLayer::Foreground,
    instance: 0,
};

#[derive(Clone, Copy)]
struct Pad {
    buttons: [Option<InputOwner>; Button::ALL.len()],
    axes: [Option<InputOwner>; Axis::ALL.len()],
    keyboard: bool,
    any_foreground: bool,
    full_foreground: bool,
}

impl Pad {
    fn compile(routes: Option<&InputRoutes>) -> Self {
        let resolve = |mask| routes.map_or(Some(LEGACY), |r| r.resolve(mask, Screen::Main, None));
        let buttons = std::array::from_fn(|i| resolve(InputMask::button(Button::ALL[i])));
        let axes = std::array::from_fn(|i| resolve(InputMask::axis(Axis::ALL[i])));
        let mut keyboard = false;
        let mut any_foreground = false;
        let mut full_foreground = true;
        for owner in Button::ALL
            .iter()
            .filter(|b| !b.reserved())
            .map(|&b| buttons[b as usize])
            .chain(axes)
        {
            keyboard |= owner.is_some_and(|o| o.layer == InputLayer::Keyboard);
            let foreground = owner.is_some_and(|o| o.layer == InputLayer::Foreground);
            any_foreground |= foreground;
            full_foreground &= foreground;
        }
        Self {
            buttons,
            axes,
            keyboard,
            any_foreground,
            full_foreground,
        }
    }

    fn owner(&self, device: &Device, source: Source) -> Option<InputOwner> {
        match source {
            Source::Pad(_, Button::LeftTrigger) if device.analog_triggers[0] => {
                self.axes[Axis::LeftTrigger.index()]
            }
            Source::Pad(_, Button::RightTrigger) if device.analog_triggers[1] => {
                self.axes[Axis::RightTrigger.index()]
            }
            Source::Pad(_, button) => self.buttons[button as usize],
            Source::Stick(_, index) | Source::StickDirection(_, index, _) => self.axes[index * 2],
            _ => None,
        }
    }
}

pub(super) struct Routing {
    pub(super) routes: Option<Box<InputRoutes>>,
    pad: Pad,
    // One start time per capability. A revision alone is not a lease change.
    button_since: [Option<Instant>; Button::ALL.len()],
    axis_since: [Option<Instant>; Axis::ALL.len()],
    contacts: [Option<(Contact, InputOwner)>; CONTACTS],
    last_press: u64,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            routes: None,
            pad: Pad::compile(None),
            button_since: [None; Button::ALL.len()],
            axis_since: [None; Axis::ALL.len()],
            contacts: [None; CONTACTS],
            last_press: 0,
        }
    }
}

impl Routing {
    pub(super) fn capture_changed(&mut self, now: Instant) {
        self.button_since.fill(Some(now));
        self.axis_since.fill(Some(now));
    }

    fn changed(&mut self, next: &Pad, now: Instant) {
        for &button in Button::ALL {
            let i = button as usize;
            if self.pad.buttons[i] != next.buttons[i] {
                self.button_since[i] = Some(now);
            }
        }
        for &axis in Axis::ALL {
            let i = axis.index();
            if self.pad.axes[i] != next.axes[i] {
                self.axis_since[i] = Some(now);
            }
        }
    }

    fn predates_owner(&self, sample: DeviceSample, at: Instant) -> bool {
        match sample {
            DeviceSample::Button { button, .. } if button.reserved() => None,
            DeviceSample::Button { button, .. } => self.button_since[button as usize],
            DeviceSample::Axis { axis, .. } => self.axis_since[axis.index()],
        }
        .is_some_and(|since| at < since)
    }
}

fn retire_stick(device: &mut Device, index: usize, preset: &Preset) {
    let zone = preset
        .stick_for_layer(index, device.fn_active)
        .deadzone
        .min(StickConfig::for_mode(StickMode::Directions).deadzone);
    block_stick(device, index, zone);
    device.nav[index] = None;
    device.raw_axes[index * 2..index * 2 + 2].fill(0);
}

impl Engine {
    // A complete report may have waited for the other node, or an edge for
    // the rest of its report. Adopt old levels without creating new actions.
    // This runs before the mapped frame's modifier pass as well.
    pub(super) fn consume_old_sample(&mut self, event: &PhysicalEvent) -> bool {
        let (device, at, sample) = match *event {
            PhysicalEvent::Timed { device, at, sample }
            | PhysicalEvent::Buffered { device, at, sample } => (device, at, sample),
            _ => return false,
        };
        if !self.routing.predates_owner(sample, at) {
            return false;
        }
        let Some(device) = self.devices.get_mut(&device) else {
            return true;
        };
        let (button, pressed) = match sample {
            DeviceSample::Button { button, pressed } => (button, pressed),
            DeviceSample::Axis {
                axis,
                raw,
                normalized,
            } => {
                let normalized = sanitize_axis(axis, normalized);
                device.axes[axis.index()] = normalized;
                if !axis.trigger() {
                    let index = axis.index() / 2;
                    retire_stick(device, index, &self.preset);
                    return true;
                }
                device.raw_axes[axis.index()] = raw;
                let index = usize::from(axis == Axis::RightTrigger);
                let button = trigger_button(axis);
                device.trigger_blocked[index] = normalized > self.preset.triggers.release;
                device.trigger_center[index] =
                    trigger_needs_center(device, self.preset.mode, axis.index());
                let down = sample_trigger(
                    device,
                    axis,
                    self.preset.mode,
                    normalized,
                    self.preset.triggers,
                    device.held.contains(button),
                );
                (button, down)
            }
        };
        if pressed {
            device.held.insert(button);
            device.blocked.insert(button);
        } else {
            device.held.remove(button);
            device.blocked.remove(button);
        }
        true
    }

    pub(super) fn routed(&mut self, owner: InputOwner, action: RoutedAction, phase: InputPhase) {
        self.event(InputEvent::Routed {
            generation: self.generation,
            owner,
            action,
            phase,
            pressed_at: None,
        });
    }

    pub(super) fn source_owner(&self, source: Source) -> Option<InputOwner> {
        let id = match source {
            Source::Pad(id, _) | Source::Stick(id, _) | Source::StickDirection(id, ..) => id,
            _ => return None,
        };
        self.routing.pad.owner(self.devices.get(&id)?, source)
    }

    pub(super) fn game_axis(&self, axis: Axis) -> bool {
        self.routing.pad.axes[axis.index()]
            .is_some_and(|owner| owner.layer == InputLayer::Foreground)
    }

    pub(super) fn owns_pad(&self) -> bool {
        self.routing.pad.full_foreground
    }

    pub(crate) fn foreground_instance(&self) -> Option<u64> {
        self.routing
            .routes
            .as_ref()
            .map_or(Some(LEGACY.instance), |r| r.foreground_instance())
    }

    pub(crate) fn route_revision(&self) -> Option<u64> {
        self.routing.routes.as_ref().map(|r| r.revision)
    }

    pub(crate) fn keyboard_intercepting(&self) -> bool {
        self.keyboard_captured()
            || self.main_awake
                && !self.pending
                && self.target != Target::Disabled
                && self.routing.pad.keyboard
    }

    pub(super) fn private_pad_allowed(&self) -> bool {
        self.routing.pad.any_foreground
    }

    pub(super) fn touching(&self) -> bool {
        self.routing
            .contacts
            .iter()
            .flatten()
            .any(|(c, _)| matches!(c.kind, ContactKind::Touch(_)))
    }

    pub(super) fn bottom_owner(&self) -> Option<InputOwner> {
        self.routing.routes.as_ref().map_or(Some(LEGACY), |r| {
            r.resolve(InputMask::TOUCH, Screen::Bottom, None)
        })
    }

    pub(super) fn bottom_allowed(&self) -> bool {
        self.bottom_owner()
            .is_some_and(|o| matches!(o.layer, InputLayer::Foreground | InputLayer::Keyboard))
    }

    pub(super) fn install_routes(&mut self, routes: Box<InputRoutes>, now: Instant) {
        if routes.revision == 0
            || self.keyboard_captured()
            || self.suspended
            || !self.pending && self.target == Target::Disabled
            || self
                .routing
                .routes
                .as_ref()
                .is_some_and(|old| !routes.succeeds(old))
        {
            return;
        }
        // A newer snapshot also acknowledges an unchanged keyboard request.
        // The edge already fenced the old pad. Do not replay or reset unrelated sources.
        self.keyboard_pending_until = None;
        let next = Pad::compile(Some(&routes));
        self.routing.changed(&next, now);
        let old = self.routing.pad;
        if self.mapped.active && !old.full_foreground && next.full_foreground {
            self.mapped.resume_after = Some(now);
        }
        let changed =
            |device: &Device, source| old.owner(device, source) != next.owner(device, source);
        // Disarm only the sources that lost their lease, before exposing the new table.
        // Already held controls cannot migrate even when their old route was blocked.
        for (&id, device) in &mut self.devices {
            for &button in Button::ALL {
                if device.held.contains(button)
                    && !button.reserved()
                    && changed(device, Source::Pad(id, button))
                {
                    device.blocked.insert(button);
                    if let Some(index) = button.dpad_index() {
                        device.dpad_pointer[index] = false;
                        self.motion
                            .discard(|src, kind| src == id && kind == RelativeSource::Dpad);
                    }
                }
            }
            for index in 0..2 {
                if changed(device, Source::Stick(id, index)) {
                    retire_stick(device, index, &self.preset);
                    self.motion
                        .discard(|src, kind| src == id && kind == RelativeSource::Stick(index));
                    self.scroll
                        .discard(|src, kind| src == id && kind == RelativeSource::Stick(index));
                }
                let axis = Axis::LeftTrigger.index() + index;
                if old.axes[axis] != next.axes[axis] {
                    device.trigger_blocked[index] |=
                        device.axes[axis] > self.preset.triggers.release;
                    device.trigger_center[index] |=
                        trigger_needs_center(device, self.preset.mode, axis);
                }
            }
        }
        let bottom_changed =
            self.bottom_owner() != routes.resolve(InputMask::TOUCH, Screen::Bottom, None);
        if bottom_changed {
            self.bottom.invalidate();
        }
        self.cancel_contacts(|c, owner| {
            bottom_changed && c.screen() == Screen::Bottom || c.owner(&routes) != Some(owner)
        });
        // Source routing is immutable until every reference to the old destination
        // has been counted. In particular chords and shared mouse buttons release once.
        let repeating = self.repeat.is_some();
        self.end_changed_holds(&next, bottom_changed);
        let revision = routes.revision;
        self.routing.pad = next;
        self.routing.routes = Some(routes);
        self.directions_route_changed();
        if let Some(modifier) = self.modifier() {
            let changed_modifiers: Vec<_> = self
                .devices
                .iter()
                .filter_map(|(&id, d)| {
                    (d.fn_active && changed(d, Source::Pad(id, modifier))).then_some(id)
                })
                .collect();
            for id in changed_modifiers {
                self.update_fn(id, modifier);
            }
        }
        if !self.owns_pad() || old.axes[0] != next.axes[0] {
            self.cancel_direction_recording();
            self.change_observation(None);
        }
        if let Some(id) = self.gamepad {
            self.update_gamepad(id);
        }
        self.mapped_axes();
        if repeating {
            self.resume_direction(now);
        }
        if !self.pending {
            self.event(InputEvent::RoutesReady {
                generation: self.generation,
                revision,
            });
        }
    }

    fn end_changed_holds(&mut self, next: &Pad, bottom_changed: bool) {
        let old = self.routing.pad;
        self.end_holds_if(
            |source, devices| match source {
                Source::Pad(id, _) | Source::Stick(id, _) | Source::StickDirection(id, ..) => {
                    devices
                        .get(&id)
                        .is_none_or(|d| old.owner(d, source) != next.owner(d, source))
                }
                Source::Bottom(_) => bottom_changed,
                Source::Keyboard | Source::Remote => false,
            },
            true,
        );
    }

    pub(super) fn contact(&mut self, revision: u64, contact: Contact, phase: InputPhase) {
        let Some(routes) = &self.routing.routes else {
            return;
        };
        if phase == InputPhase::Press {
            if contact.press <= self.routing.last_press {
                return;
            }
            self.routing.last_press = contact.press;
            if routes.revision != revision
                || self.pending
                || !self.main_awake
                || self.target == Target::Disabled
                || contact
                    .bottom_group
                    .is_some_and(|group| !self.bottom.accepts(group))
            {
                return;
            }
            let Some(owner) = contact.owner(routes) else {
                return;
            };
            if self.routing.contacts.iter().flatten().any(|(c, _)| {
                c.device == contact.device
                    && c.screen() == contact.screen()
                    && c.kind == contact.kind
            }) {
                return;
            }
            let Some(slot) = self.routing.contacts.iter_mut().find(|slot| slot.is_none()) else {
                return;
            };
            *slot = Some((contact, owner));
            self.routed(owner, RoutedAction::Contact(contact), phase);
        } else {
            let Some(slot) = self.routing.contacts.iter_mut().find(|slot| {
                slot.is_some_and(|(start, _)| {
                    start.press == contact.press
                        && start.device == contact.device
                        && start.bottom_group == contact.bottom_group
                        && start.kind == contact.kind
                })
            }) else {
                return;
            };
            let (_, owner) = slot.expect("active contact");
            if matches!(phase, InputPhase::Cancel | InputPhase::Release) {
                *slot = None;
            }
            self.routed(owner, RoutedAction::Contact(contact), phase);
        }
    }

    pub(super) fn cancel_contacts(&mut self, lost: impl Fn(Contact, InputOwner) -> bool) {
        for slot in &mut self.routing.contacts {
            if let Some((contact, owner)) = *slot {
                if lost(contact, owner) {
                    *slot = None;
                    self.effects.push(Effect::Event(InputEvent::Routed {
                        generation: self.generation,
                        owner,
                        action: RoutedAction::Contact(contact),
                        phase: InputPhase::Cancel,
                        pressed_at: None,
                    }));
                }
            }
        }
    }

    pub(super) fn start_observation(&mut self, observation: Observation) {
        self.start_sampling(observation, false);
    }

    pub(super) fn start_direction_recording(&mut self, observation: Observation) {
        self.start_sampling(observation, true);
    }

    fn start_sampling(&mut self, observation: Observation, directions: bool) {
        if observation.generation <= self.latest_observation {
            return;
        }
        self.latest_observation = observation.generation;
        self.cancel_direction_recording();
        if self.pending
            || !self.main_awake
            || !matches!(self.target, Target::Ui { .. })
            || self.keyboard_captured()
            || !self.owns_pad()
            || !self.devices.contains_key(&observation.device)
            || directions && !self.recording_source(observation.device)
        {
            self.change_observation(None);
            self.event(InputEvent::ObservationLost(observation));
            return;
        }
        self.change_observation(Some(observation));
        self.direction_recording = directions;
    }

    fn recording_source(&self, id: u64) -> bool {
        self.devices.get(&id).is_some_and(|device| {
            device.controller == Controller::InputPlumber
                && !device.keyboard
                && [
                    Button::Up,
                    Button::Right,
                    Button::Down,
                    Button::Left,
                    Button::South,
                    Button::East,
                ]
                .into_iter()
                .all(|button| device.available.contains(button))
        }) && self
            .devices
            .values()
            .any(|device| device.controller == Controller::InputPlumber && device.keyboard)
    }

    pub(super) fn cancel_direction_recording(&mut self) {
        if let Some(observation) = self.observe.filter(|_| self.direction_recording) {
            self.change_observation(None);
            self.event(InputEvent::ObservationLost(observation));
        }
    }

    pub(crate) fn recording_observation(&self, observation: Observation) -> bool {
        self.direction_recording && self.observe == Some(observation)
    }

    pub(super) fn stop_observation(&mut self, observation: Observation) {
        self.latest_observation = self.latest_observation.max(observation.generation);
        if self.observe == Some(observation) {
            self.change_observation(None);
        }
    }

    pub(super) fn change_observation(&mut self, observation: Option<Observation>) {
        if self.direction_recording {
            self.effects.retain(|effect| !matches!(effect,
                Effect::Event(InputEvent::Observed { observation, .. }) if Some(*observation) == self.observe
            ));
        }
        self.direction_recording = false;
        self.recording_center = false;
        if observation.is_some() {
            self.invalidate_directions(false);
        }
        if let Some(previous) = self.observe.take() {
            self.stop_controller(previous.device);
        }
        if let Some(next) = observation {
            self.stop_controller(next.device);
            self.observe = Some(next);
            self.waiting_neutral = next.generation != 0 && !self.neutral(next.device);
        }
    }

    fn neutral(&self, device: u64) -> bool {
        self.devices
            .iter()
            .filter(|&(&id, _)| self.shares_controller(id, device))
            .all(|(_, d)| {
                d.held.is_empty()
                    && (0..2).all(|i| {
                        let (x, y) = vector(d, i);
                        x.hypot(y) <= self.preset.stick_for_layer(i, false).deadzone
                            && d.axes[Axis::LeftTrigger.index() + i] <= self.preset.triggers.release
                    })
            })
    }

    pub(super) fn observe_sample(&mut self, device: u64, sample: DeviceSample) {
        let Some(observation) = self.observe else {
            return;
        };
        if self.waiting_neutral {
            self.waiting_neutral = !self.neutral(observation.device);
            return;
        }
        if observation.device != device {
            return;
        }
        if self.direction_recording {
            let DeviceSample::Button { button, pressed } = sample else {
                return;
            };
            if button.dpad_index().is_some() {
                if self.directions.frame_directions.count_ones() > 1 {
                    self.recording_center = !self.direction_centered(device);
                    return;
                }
                if self.recording_center {
                    self.recording_center = !self.direction_centered(device);
                    return;
                }
            } else if !matches!(button, Button::South | Button::East) {
                return;
            }
            if !pressed {
                return;
            }
        }
        if observation.generation != 0 {
            self.event(InputEvent::Observed {
                observation,
                sample,
            });
        } else {
            self.event(match sample {
                DeviceSample::Button { button, pressed } => InputEvent::PhysicalButton {
                    device,
                    button,
                    pressed,
                },
                DeviceSample::Axis {
                    axis,
                    raw,
                    normalized,
                } => InputEvent::PhysicalAxis {
                    device,
                    axis,
                    raw,
                    normalized,
                },
            });
        }
    }
}
