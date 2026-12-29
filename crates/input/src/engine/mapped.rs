use super::*;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Disabled,
    Hold(OutputButton),
    Chord([Option<Key>; Preset::MAX_CHORD_KEYS]),
    Scroll(i8, i8),
    System(SystemAction),
    Pointer,
}

impl From<&Binding> for Action {
    fn from(binding: &Binding) -> Self {
        match binding {
            Binding::Disabled => Self::Disabled,
            Binding::Key { key } => Self::Hold(OutputButton::Key(*key)),
            Binding::MouseButton { button } => Self::Hold(OutputButton::Mouse(*button)),
            Binding::GamepadButton { button } => Self::Hold(OutputButton::Gamepad(*button)),
            Binding::Chord { keys } => Self::Chord(std::array::from_fn(|i| keys.get(i).copied())),
            Binding::Scroll {
                horizontal,
                vertical,
            } => Self::Scroll(*horizontal, *vertical),
            Binding::System { action } => Self::System(*action),
            Binding::Pointer => Self::Pointer,
        }
    }
}

impl Action {
    pub(super) fn button(preset: &Preset, button: Button, layer: bool) -> Self {
        Self::from(preset.resolved_binding(button, layer).as_ref())
    }
}

pub(super) struct Rules {
    buttons: [[Action; Button::ALL.len()]; 2],
    directions: [[[Action; 4]; 2]; 2],
}

impl Rules {
    pub fn compile(preset: &Preset) -> Self {
        Self {
            buttons: [false, true].map(|layer| {
                std::array::from_fn(|index| Action::button(preset, Button::ALL[index], layer))
            }),
            directions: [false, true].map(|layer| {
                [0, 1].map(|stick| {
                    preset
                        .directions_for_layer(stick, layer)
                        .each_ref()
                        .map(Action::from)
                })
            }),
        }
    }
}

#[derive(Default)]
pub(super) struct Runtime {
    pub sources: Option<[u64; 2]>,
    pub active: bool,
    pub axes: [i32; 6],
    pub digital_triggers: [bool; 2],
    pub rules: Option<Box<Rules>>,
}

impl Runtime {
    pub fn includes(&self, id: u64) -> bool {
        self.sources.is_some_and(|sources| sources.contains(&id))
    }

    pub fn button(&self, key: Button, layer: bool) -> Action {
        self.rules.as_ref().map_or(Action::Disabled, |rules| {
            rules.buttons[layer as usize][key as usize]
        })
    }

    pub fn analog_target(&self, button: Button, layer: bool) -> Option<Axis> {
        match self.button(button, layer) {
            Action::Hold(OutputButton::Gamepad(target)) => match target.xbox_target() {
                Some(XboxTarget::Trigger(axis)) => Some(axis),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn direction(&self, stick: usize, direction: usize, layer: bool) -> Action {
        self.rules.as_ref().map_or(Action::Disabled, |rules| {
            rules.directions[layer as usize][stick][direction]
        })
    }
}

pub(super) fn modifier_edge(event: &PhysicalEvent, modifier: Button) -> bool {
    match event {
        PhysicalEvent::Button { button, .. }
        | PhysicalEvent::Timed {
            sample: DeviceSample::Button { button, .. },
            ..
        } => *button == modifier,
        PhysicalEvent::Axis { axis, .. }
        | PhysicalEvent::Timed {
            sample: DeviceSample::Axis { axis, .. },
            ..
        } if axis.trigger() => trigger_button(*axis) == modifier,
        _ => false,
    }
}

impl Engine {
    pub(crate) fn mapped_mode(&self) -> bool {
        self.preset.mode == OutputMode::MappedXbox && matches!(self.target, Target::Game { .. })
    }

    pub(crate) fn set_mapped_sources(&mut self, sources: Option<[u64; 2]>) {
        self.mapped.sources = sources;
    }

    pub(crate) fn set_mapped_active(&mut self, active: bool) {
        if !self.mapped_mode() {
            return;
        }
        if self.mapped.active && !active {
            self.revoke_mapped(true);
        } else if active && !self.mapped.active {
            if let Some(device) = self
                .mapped
                .sources
                .and_then(|sources| self.devices.get_mut(&sources[0]))
            {
                // The backend has already confirmed neutral hardware. The
                // custom deadzones can be narrower than its neutral tolerance.
                // Require those sticks to center before using their samples.
                device.raw_axes.fill(0);
                block_device(device, &self.preset);
            }
        }
        self.mapped.active = active;
    }

    pub(crate) fn revoke_mapped(&mut self, keep_keyboard_request: bool) {
        if !self.mapped_mode() {
            return;
        }
        self.effects.retain(|effect| match effect {
            Effect::Output(OutputEvent::Button(_, false) | OutputEvent::RawAxis(_, 0)) => true,
            Effect::Output(_) => false,
            Effect::Event(InputEvent::Screenshot(ScreenshotPress {
                source: ScreenshotSource::Mapped { .. },
                ..
            })) => false,
            Effect::Event(InputEvent::SidebarGesture {
                press:
                    SidebarPress {
                        source: SidebarSource::Mapping { .. },
                        ..
                    },
                ..
            }) => false,
            Effect::Event(InputEvent::MappedSystem { action, .. }) => {
                keep_keyboard_request && *action == SystemAction::ToggleKeyboard
            }
            _ => true,
        });
        self.reset_pad_gate();
        // Losing the private output lease also retires bottom output, except
        // when that lease is merely paused for the main keyboard.
        if !keep_keyboard_request
            || self.keyboard_pending_until.is_none() && !self.keyboard_intercepting()
        {
            self.cancel(|source| matches!(source, Source::Bottom(_)));
        }
        self.mapped.active = false;
    }

    pub(super) fn mapped_input(&self, id: u64) -> bool {
        self.mapped_mode() && self.mapped.active && self.mapped.includes(id)
    }

    pub(crate) fn mapped_frame(
        &mut self,
        device: u64,
        events: &mut Vec<PhysicalEvent>,
        now: Instant,
    ) {
        let modifier = self.modifier().filter(|button| {
            self.mapped.includes(device)
                && !(*button == Button::Extra
                    && self.keys == SystemKeys::PocketDs
                    && (self.keyboard_captured()
                        || self
                            .source_owner(Source::Pad(device, *button))
                            .is_some_and(|owner| owner.layer != InputLayer::Foreground)))
        });
        if let Some(modifier) = modifier {
            let mut edge = None;
            for event in events.iter().filter(|event| modifier_edge(event, modifier)) {
                match *event {
                    PhysicalEvent::Button { pressed, .. }
                    | PhysicalEvent::Timed {
                        sample: DeviceSample::Button { pressed, .. },
                        ..
                    } => edge = Some(pressed),
                    PhysicalEvent::Axis {
                        axis,
                        raw,
                        normalized,
                        ..
                    }
                    | PhysicalEvent::Timed {
                        sample:
                            DeviceSample::Axis {
                                axis,
                                raw,
                                normalized,
                            },
                        ..
                    } => {
                        if let Some(value) = self.sample_axis(device, axis, raw, normalized, now) {
                            let state = self.devices.get_mut(&device).expect("sampled modifier");
                            let held = edge.unwrap_or_else(|| state.held.contains(modifier));
                            edge = Some(sample_trigger(
                                state,
                                axis,
                                self.preset.mode,
                                value,
                                self.preset.triggers,
                                held,
                            ));
                        }
                    }
                    _ => {}
                }
            }
            if let Some(pressed) = edge {
                self.button(device, modifier, pressed, now);
            }
        }
        for event in events.drain(..) {
            if !modifier.is_some_and(|modifier| modifier_edge(&event, modifier)) {
                self.physical(event, now);
            }
        }
        self.mapped_axes();
    }

    pub(super) fn mapped_axes(&mut self) {
        let Some([id, _]) = self.mapped.sources.filter(|_| self.mapped.active) else {
            return;
        };
        let Some(device) = self.devices.get(&id) else {
            return;
        };
        if self.keyboard_captured() || self.keyboard_pending_until.is_some() || !self.main_awake {
            return;
        }
        let mut next = [0; 6];
        for source in StickSide::ALL {
            let index = source.index();
            let config = self.preset.stick_for_layer(index, device.fn_active);
            if !self.game_axis(Axis::ALL[index * 2])
                || config.mode != StickMode::Gamepad
                || device.stick_center[index].is_some()
            {
                continue;
            }
            let policy = self.preset.xbox_stick_for_layer(*source, device.fn_active);
            let pair = if policy.adjusted {
                let (x, y) = if device.stick_active[index] {
                    curved_vector(device, index, config)
                } else {
                    (0.0, 0.0)
                };
                [scale_stick(x), scale_stick(y)]
            } else {
                [device.raw_axes[index * 2], device.raw_axes[index * 2 + 1]]
            };
            let at = policy.target.index() * 2;
            next[at..at + 2].copy_from_slice(&pair);
        }
        for (index, source) in [Axis::LeftTrigger, Axis::RightTrigger]
            .into_iter()
            .enumerate()
        {
            if self.mapped.digital_triggers[index] {
                next[source.index()] = 255;
            }
            if !self.game_axis(source)
                || device.trigger_center[index]
                || !device.analog_triggers[index]
            {
                continue;
            }
            let button = trigger_button(source);
            if self.modifier() == Some(button) {
                continue;
            }
            if let Some(target) = self.mapped.analog_target(button, device.fn_active) {
                next[target.index()] = next[target.index()].max(device.raw_axes[source.index()]);
            }
        }
        for &axis in Axis::ALL {
            let index = axis.index();
            if std::mem::replace(&mut self.mapped.axes[index], next[index]) != next[index] {
                self.out(OutputEvent::RawAxis(axis, next[index]));
            }
        }
    }
}

fn scale_stick(value: f32) -> i32 {
    let scale = if value < 0.0 { 32768.0 } else { 32767.0 };
    (value * scale).round() as i32
}
