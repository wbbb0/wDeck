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
            Binding::Disabled | Binding::SwitchApplication { .. } => Self::Disabled,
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
    // After partial capture, a queued overrun may predate the return of
    // ownership. A fresh timed Xbox report proves the stream crossed it.
    pub resume_after: Option<Instant>,
    pub axes: [i32; 6],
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

pub(crate) fn modifier_sample(event: &PhysicalEvent, modifier: Button) -> Option<DeviceSample> {
    let (_, sample) = event.sample()?;
    let button = match sample {
        DeviceSample::Button { button, .. } => button,
        DeviceSample::Axis { axis, .. } if axis.trigger() => trigger_button(axis),
        _ => return None,
    };
    (button == modifier).then_some(sample)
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
            self.mapped.resume_after = None; // backend verified both queues empty
            let foreground = [self.game_axis(Axis::LeftX), self.game_axis(Axis::RightX)];
            if let Some(device) = self
                .mapped
                .sources
                .and_then(|sources| self.devices.get_mut(&sources[0]))
            {
                // Start with no residuals. Raw sticks share the backend's
                // verified hardware center even when swapped. Calibrated
                // controls must still satisfy their own deadzones.
                device.raw_axes.fill(0);
                block_device(device, &self.preset);
                for &side in StickSide::ALL {
                    let index = side.index();
                    if foreground[index] && self.preset.raw_xbox_stick_target(side).is_some() {
                        device.stick_center[index] = None;
                    }
                }
            }
        }
        self.mapped.active = active;
    }

    pub(crate) fn revoke_mapped(&mut self, keep_keyboard_request: bool) {
        if !self.mapped_mode() {
            return;
        }
        if !keep_keyboard_request || self.directions.keyboard.is_none() {
            self.invalidate_directions(false);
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
            Effect::Shortcut {
                event: InputEvent::MappedSystem { .. },
                ..
            } => false,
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
        let owns_group = self.directions.report.is_none();
        let mut report = DirectionReport::default();
        for event in events.iter() {
            report.observe(event);
        }
        self.directions.frame_directions = report.directions;
        if owns_group {
            self.direction_report(Some(report));
        }
        if let Some(start) = self.mapped.resume_after {
            if self.mapped.sources.is_some_and(|pair| device == pair[0])
                && events
                    .iter()
                    .any(|event| matches!(event, PhysicalEvent::Timed { at, .. } if *at >= start))
            {
                self.mapped.resume_after = None;
            }
        }
        let modifier = self.modifier().filter(|button| {
            (self.mapped.includes(device) || self.managed_controller(device))
                && !(*button == Button::Extra
                    && self.chassis_owns_extra(
                        device,
                        self.source_owner(Source::Pad(device, *button)),
                        false,
                    ))
        });
        let mut release_after = None;
        if let Some(modifier) = modifier {
            let mut edge = None;
            let mut digital_press = false;
            for event in events.iter() {
                let Some(sample) = modifier_sample(event, modifier) else {
                    continue;
                };
                if self.consume_old_sample(event) {
                    continue;
                }
                match sample {
                    DeviceSample::Button { pressed, .. } => {
                        digital_press |= pressed;
                        edge = Some(pressed);
                    }
                    DeviceSample::Axis {
                        axis,
                        raw,
                        normalized,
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
                }
            }
            if let Some(pressed) = edge {
                // A complete digital tap belongs to this report. Its final
                // release must not turn a chord into a base-layer press.
                self.button(device, modifier, pressed || digital_press, now);
                if !pressed && digital_press {
                    release_after = Some(modifier);
                }
            }
        }
        for event in events.drain(..) {
            if !modifier.is_some_and(|modifier| modifier_sample(&event, modifier).is_some()) {
                self.physical(event, now);
            }
        }
        if let Some(modifier) = release_after {
            self.button(device, modifier, false, now);
        }
        self.mapped_axes();
        self.directions.frame_directions = 0;
        if owns_group {
            self.direction_report(None);
        }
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
