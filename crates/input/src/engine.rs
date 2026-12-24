use crate::{bottom::BottomGate, *};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::{Duration, Instant},
};

const REPEAT_DELAY: Duration = Duration::from_millis(360);
const DOUBLE: Duration = Duration::from_millis(230);
const HOLD: Duration = Duration::from_millis(520);

pub(crate) enum Effect {
    Event(InputEvent),
    Output(OutputEvent),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
    Pad(u64, Button),
    Stick(u64, usize),
    Bottom(OutputButton),
}

impl Source {
    fn belongs(self, device: u64) -> bool {
        matches!(self, Self::Pad(id, _) | Self::Stick(id, _) if id == device)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Destination {
    Output(OutputButton),
    Navigation(Navigation),
}

struct Held {
    source: Source,
    destination: Destination,
}

#[derive(Default)]
struct Device {
    held: BTreeSet<Button>,
    blocked: BTreeSet<Button>,
    axes: [f32; 6],
    stick_blocked: [bool; 2],
    stick_active: [bool; 2],
    nav: [Option<Navigation>; 2],
    trigger_blocked: [bool; 2],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HomePhase {
    First,
    Between,
    Second,
}

struct HomePress {
    device: u64,
    phase: HomePhase,
    due: Instant,
    notice: Option<Notice>,
}

pub(crate) struct Engine {
    pub generation: u64,
    pub pending: bool,
    suspended: bool,
    pub target: Target,
    preset: Preset,
    devices: BTreeMap<u64, Device>,
    holds: Vec<Held>,
    repeat: Option<(Navigation, Instant)>,
    gamepad: Option<u64>,
    gamepad_axes: [f32; 6],
    notice: Option<Notice>,
    quiet: bool,
    double: bool,
    home: Option<HomePress>,
    observe: Option<u64>,
    bottom: BottomGate,
    idle_tracking: bool,
    main_awake: bool,
    activity_at: Option<Instant>,
    last_tick: Option<Instant>,
    motion: (f32, f32),
    scroll: (f32, f32),
    pub effects: Vec<Effect>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            generation: 0,
            pending: false,
            suspended: false,
            target: Target::Disabled,
            preset: Preset::desktop(),
            devices: BTreeMap::new(),
            holds: Vec::new(),
            repeat: None,
            gamepad: None,
            gamepad_axes: [0.0; 6],
            notice: None,
            quiet: false,
            double: true,
            home: None,
            observe: None,
            bottom: BottomGate::default(),
            idle_tracking: false,
            main_awake: true,
            activity_at: None,
            last_tick: None,
            motion: (0.0, 0.0),
            scroll: (0.0, 0.0),
            effects: Vec::new(),
        }
    }
}

impl Engine {
    fn activity(&mut self, now: Instant) {
        if self.idle_tracking
            && self
                .activity_at
                .is_none_or(|at| now.duration_since(at) >= Duration::from_millis(200))
        {
            self.activity_at = Some(now);
            self.event(InputEvent::Activity);
        }
    }
    pub fn event(&mut self, event: InputEvent) {
        self.effects.push(Effect::Event(event));
    }

    fn out(&mut self, event: OutputEvent) {
        self.effects.push(Effect::Output(event));
    }

    fn emit_hold(&mut self, destination: Destination, pressed: bool) {
        match destination {
            Destination::Output(button) => self.out(OutputEvent::Button(button, pressed)),
            Destination::Navigation(action) => self.event(InputEvent::Navigate {
                generation: self.generation,
                action,
                pressed,
            }),
        }
    }

    fn hold(&mut self, source: Source, destination: Destination) {
        if self
            .holds
            .iter()
            .any(|held| held.source == source && held.destination == destination)
        {
            return;
        }
        let already = self
            .holds
            .iter()
            .any(|held| held.destination == destination);
        self.holds.push(Held {
            source,
            destination,
        });
        if !already {
            self.emit_hold(destination, true);
        }
    }

    fn release(&mut self, remove: impl Fn(Source) -> bool) {
        // Reverse physical binding order so a chord releases its base key first.
        for index in (0..self.holds.len()).rev() {
            if !remove(self.holds[index].source) {
                continue;
            }
            let destination = self.holds.remove(index).destination;
            if !self
                .holds
                .iter()
                .any(|held| held.destination == destination)
            {
                if self
                    .repeat
                    .is_some_and(|(a, _)| destination == Destination::Navigation(a))
                {
                    self.repeat = None;
                }
                self.emit_hold(destination, false);
            }
        }
    }

    fn neutralize_gamepad(&mut self) {
        for &axis in Axis::ALL {
            if std::mem::take(&mut self.gamepad_axes[axis.index()]) != 0.0 {
                self.out(OutputEvent::Axis(axis, 0.0));
            }
        }
    }

    pub fn native(&self) -> bool {
        self.preset.mode == OutputMode::Native
    }

    fn direction(action: Navigation) -> bool {
        matches!(
            action,
            Navigation::Left | Navigation::Right | Navigation::Up | Navigation::Down
        )
    }

    fn release_navigation(&mut self, source: Source, now: Instant) {
        let repeating = self.repeat.is_some();
        self.release(|held| held == source);
        if repeating && self.repeat.is_none() {
            self.repeat = self
                .holds
                .iter()
                .rev()
                .find_map(|held| match held.destination {
                    Destination::Navigation(action) if Self::direction(action) => {
                        Some((action, now + REPEAT_DELAY))
                    }
                    _ => None,
                });
        }
    }

    fn navigate(&mut self, source: Source, action: Navigation, now: Instant) {
        self.hold(source, Destination::Navigation(action));
        if Self::direction(action) {
            if self.repeat.is_none_or(|(active, _)| active != action) {
                self.repeat = Some((action, now + REPEAT_DELAY));
            }
        } else {
            self.repeat = None;
        }
    }

    /// Poll after physical releases. A stalled loop must never replay a backlog.
    pub fn repeat_navigation(&mut self, now: Instant) {
        if let Some((action, due)) = self.repeat {
            if now >= due && matches!(self.target, Target::Ui { .. }) {
                self.emit_hold(Destination::Navigation(action), true);
                self.repeat = Some((action, now + Duration::from_millis(70)));
            }
        }
    }

    pub fn close_gate(&mut self) {
        self.suspended = false;
        self.repeat = None;
        self.release(|_| true);
        self.neutralize_gamepad();
        self.gamepad = None;
        self.home = None;
        self.motion = (0.0, 0.0);
        self.scroll = (0.0, 0.0);
        self.bottom.invalidate();
        for device in self.devices.values_mut() {
            block_device(device, &self.preset);
        }
        self.target = Target::Disabled;
    }

    pub fn begin_focus(&mut self, generation: u64) -> bool {
        if generation <= self.generation {
            return false;
        }
        self.close_gate();
        self.generation = generation;
        self.pending = true;
        true
    }

    pub fn confirm_focus(&mut self, generation: u64, target: Target, preset: Preset) {
        if !self.pending || generation != self.generation {
            return;
        }
        self.preset = preset;
        for device in self.devices.values_mut() {
            block_device(device, &self.preset);
        }
        self.target = target;
        self.pending = false;
        self.event(InputEvent::FocusReady { generation });
    }

    pub fn suspend_controls(&mut self) {
        self.pending = false;
        self.suspended = true;
    }

    pub fn apply_preset(&mut self, preset: Preset, target: Target) {
        self.preset = preset;
        for device in self.devices.values_mut() {
            block_device(device, &self.preset);
        }
        self.target = target;
    }

    pub fn configure(&mut self, command: InputCommand, now: Instant) {
        match command {
            InputCommand::SetNotice(notice) => self.notice = notice,
            InputCommand::SetQuiet(quiet) => {
                self.quiet = quiet;
                if quiet {
                    self.notice = None;
                }
            }
            InputCommand::SetDoubleClick(enabled) => {
                if self.double != enabled {
                    self.home = None;
                }
                self.double = enabled;
            }
            InputCommand::ObserveDevice(device) => {
                self.observe = device;
                self.release(|src| device.is_some_and(|id| src.belongs(id)));
                if device.is_some() && self.gamepad == device {
                    self.gamepad = None;
                    self.neutralize_gamepad();
                }
                if device.is_some()
                    && self
                        .home
                        .as_ref()
                        .is_some_and(|press| Some(press.device) == device)
                {
                    self.home = None;
                }
                if let Some(state) = device.and_then(|id| self.devices.get_mut(&id)) {
                    block_device(state, &self.preset);
                }
            }
            InputCommand::SetBottomTimeout(seconds) => self.bottom.set_timeout(seconds, now),
            InputCommand::SetIdleTracking(enabled) => {
                self.idle_tracking = enabled;
                self.activity_at = None;
            }
            InputCommand::SetMainAwake(awake) => {
                self.main_awake = awake;
                if !awake {
                    self.release(|_| true);
                    self.neutralize_gamepad();
                    self.home = None;
                    for device in self.devices.values_mut() {
                        block_device(device, &self.preset);
                    }
                }
                self.event(InputEvent::MainGate { awake });
            }
            InputCommand::SetBottomState(state) => {
                self.release(|source| matches!(source, Source::Bottom(_)));
                if let Some(request) = self.bottom.set_state(state, now) {
                    self.event(InputEvent::BottomWake { request });
                }
            }
            InputCommand::BottomContacts {
                generation,
                sequence,
                count,
            } if generation == self.generation => {
                if count > 0 {
                    self.activity(now);
                }
                let permitted = self.target != Target::Disabled && self.main_awake;
                if let Some(request) = self.bottom.contacts(sequence, count, permitted, now) {
                    self.event(InputEvent::BottomWake { request });
                }
            }
            InputCommand::BottomBrightness { request, restored } => {
                self.bottom.brightness(request, restored, now)
            }
            InputCommand::BottomAction {
                generation,
                sequence,
                action,
            } if generation == self.generation
                && self.target != Target::Disabled
                && self.main_awake
                && self.bottom.accepts(sequence) =>
            {
                self.bottom_action(action)
            }
            _ => (),
        }
    }

    fn bottom_action(&mut self, action: BottomAction) {
        if matches!(self.target, Target::Game { .. }) && self.preset.mode == OutputMode::Gamepad {
            return;
        }
        match action {
            BottomAction::Key { key, pressed } => self.bottom_hold(OutputButton::Key(key), pressed),
            BottomAction::MouseButton { button, pressed } => {
                self.bottom_hold(OutputButton::Mouse(button), pressed)
            }
            BottomAction::Move { dx, dy } => self.out(OutputEvent::Move(dx, dy)),
            BottomAction::Scroll {
                horizontal,
                vertical,
            } => self.out(OutputEvent::Scroll(
                horizontal.clamp(-32, 32),
                vertical.clamp(-32, 32),
            )),
        }
    }

    fn bottom_hold(&mut self, button: OutputButton, pressed: bool) {
        let source = Source::Bottom(button);
        if pressed {
            self.hold(source, Destination::Output(button));
        } else {
            self.release(|held| held == source);
        }
    }

    pub fn physical(&mut self, event: PhysicalEvent, now: Instant) {
        match event {
            PhysicalEvent::LocalActivity { active, reliable } => {
                if self.idle_tracking {
                    self.event(InputEvent::ActivityCoverage { reliable });
                    if active {
                        self.activity(now);
                    }
                }
            }
            PhysicalEvent::Connect {
                info,
                held,
                mut axes,
            } => {
                if self.devices.contains_key(&info.id) {
                    return;
                }
                for &axis in Axis::ALL {
                    axes[axis.index()] = sanitize_axis(axis, axes[axis.index()]);
                }
                let mut device = Device {
                    held: held.into_iter().collect(),
                    axes,
                    ..Device::default()
                };
                for axis in [Axis::LeftTrigger, Axis::RightTrigger] {
                    if axes[axis.index()] >= self.preset.triggers.press {
                        device.held.insert(trigger_button(axis));
                    }
                }
                block_device(&mut device, &self.preset);
                self.devices.insert(info.id, device);
                self.event(InputEvent::DeviceAdded(info));
            }
            PhysicalEvent::Disconnect { device } => {
                if self.devices.remove(&device).is_none() {
                    return;
                }
                self.release(|source| source.belongs(device));
                if self.home.as_ref().is_some_and(|home| home.device == device) {
                    self.home = None;
                }
                if self.gamepad == Some(device) {
                    self.gamepad = None;
                    self.neutralize_gamepad();
                }
                if self.observe == Some(device) {
                    self.observe = None;
                }
                self.event(InputEvent::DeviceRemoved { device });
            }
            PhysicalEvent::Button {
                device,
                button,
                pressed,
            } => self.button(device, button, pressed, now),
            PhysicalEvent::Axis {
                device,
                axis,
                raw,
                normalized,
            } => self.axis(device, axis, raw, normalized, now),
        }
    }

    fn button(&mut self, id: u64, button: Button, pressed: bool, now: Instant) {
        let Some(device) = self.devices.get_mut(&id) else {
            return;
        };
        let changed = if pressed {
            device.held.insert(button)
        } else {
            device.held.remove(&button)
        };
        if !changed {
            return;
        }
        if self.idle_tracking {
            self.activity_at = Some(now);
            self.effects.push(Effect::Event(InputEvent::Activity));
        }
        let blocked = if pressed {
            let blocked = !self.main_awake
                || (self.target == Target::Disabled && !(self.suspended && button.reserved()))
                || self.observe == Some(id) && !button.reserved();
            if blocked {
                device.blocked.insert(button);
            }
            blocked
        } else {
            device.blocked.remove(&button)
        };
        if self.observe == Some(id) {
            self.event(InputEvent::PhysicalButton {
                device: id,
                button,
                pressed,
            });
        }
        if blocked {
            return;
        }
        if button == Button::Home {
            self.home_button(id, pressed, now);
        } else if button == Button::QuickAccess {
            if !pressed {
                self.event(InputEvent::QuickAccess {
                    generation: self.generation,
                });
            }
        } else if pressed {
            let source = Source::Pad(id, button);
            if matches!(self.target, Target::Ui { .. }) {
                if let Some(action) = navigation(button) {
                    self.navigate(source, action, now);
                }
            } else if !self.native()
                && (self.preset.mode != OutputMode::Gamepad || self.claim_gamepad(id))
            {
                self.bind(source, self.preset.binding(button));
            }
        } else {
            self.release_navigation(Source::Pad(id, button), now);
        }
    }

    fn bind(&mut self, source: Source, binding: Binding) {
        let output = match binding {
            Binding::Disabled => return,
            Binding::Key { key } => OutputButton::Key(key),
            Binding::MouseButton { button } => OutputButton::Mouse(button),
            Binding::GamepadButton { button } => OutputButton::Gamepad(button),
            Binding::Scroll {
                horizontal,
                vertical,
            } => {
                self.out(OutputEvent::Scroll(horizontal, vertical));
                return;
            }
            Binding::Chord { keys } => {
                for key in keys {
                    self.hold(source, Destination::Output(OutputButton::Key(key)));
                }
                return;
            }
        };
        // The analog trigger is emitted by its axis, not as a second button.
        if let (Source::Pad(id, from), OutputButton::Gamepad(to)) = (source, output) {
            let trigger = match from {
                Button::LeftTrigger => Some(Axis::LeftTrigger),
                Button::RightTrigger => Some(Axis::RightTrigger),
                _ => None,
            };
            if from == to && trigger.is_some_and(|axis| self.devices[&id].axes[axis.index()] != 0.0)
            {
                return;
            }
        }
        self.hold(source, Destination::Output(output));
    }

    fn home_button(&mut self, id: u64, pressed: bool, now: Instant) {
        if pressed {
            if let Some(press) = self.home.as_mut() {
                if press.device == id && press.phase == HomePhase::Between && now < press.due {
                    press.phase = HomePhase::Second;
                    press.due = now + HOLD;
                } else if let Some(device) = self.devices.get_mut(&id) {
                    device.blocked.insert(Button::Home);
                }
                return;
            }
            let notice = self
                .notice
                .as_ref()
                .filter(|notice| !self.quiet && now < notice.visible_until)
                .cloned();
            self.home = Some(HomePress {
                device: id,
                phase: HomePhase::First,
                due: now + HOLD,
                notice,
            });
        } else if let Some(press) = self.home.as_mut().filter(|press| press.device == id) {
            if press.phase == HomePhase::Second {
                self.finish_home(Some(HomeAction::PreviousTask));
            } else if !self.double {
                self.finish_home(None);
            } else {
                press.phase = HomePhase::Between;
                press.due = now + DOUBLE;
            }
        }
    }

    fn finish_home(&mut self, action: Option<HomeAction>) {
        let Some(press) = self.home.take() else {
            return;
        };
        let action = match (action, press.notice) {
            (Some(action), _) => action,
            (None, None) => HomeAction::ToggleSwitcher,
            (None, Some(notice)) => {
                if !self.notice.as_ref().is_some_and(|live| {
                    live.id == notice.id && live.generation == notice.generation
                }) {
                    return;
                }
                HomeAction::OpenNotice {
                    id: notice.id,
                    generation: notice.generation,
                }
            }
        };
        self.event(InputEvent::Home {
            generation: self.generation,
            action,
        });
    }

    fn axis(&mut self, id: u64, axis: Axis, raw: i32, normalized: f32, now: Instant) {
        let normalized = sanitize_axis(axis, normalized);
        let Some(device) = self.devices.get_mut(&id) else {
            return;
        };
        device.axes[axis.index()] = normalized;
        if meaningful_axes(device, &self.preset) {
            self.activity(now);
        }
        if !self.main_awake {
            if let Some(device) = self.devices.get_mut(&id) {
                block_device(device, &self.preset);
            }
            return;
        }
        let observed = self.observe == Some(id);
        if observed {
            self.event(InputEvent::PhysicalAxis {
                device: id,
                axis,
                raw,
                normalized,
            });
        }
        if axis.trigger() {
            let trigger = (axis == Axis::RightTrigger) as usize;
            let device = self.devices.get_mut(&id).expect("existing device");
            let button = trigger_button(axis);
            let down = if device.held.contains(&button) {
                normalized > self.preset.triggers.release
            } else {
                normalized >= self.preset.triggers.press
            };
            if normalized <= self.preset.triggers.release {
                device.trigger_blocked[trigger] = false;
            }
            self.button(id, button, down, now);
        } else {
            let index = (axis.index() >= Axis::RightX.index()) as usize;
            self.update_stick(id, index, now);
        }
        if matches!(self.target, Target::Game { .. })
            && !observed
            && self.preset.mode == OutputMode::Gamepad
        {
            self.update_gamepad(id);
        }
    }

    fn update_stick(&mut self, id: u64, index: usize, now: Instant) {
        let config = self.stick(index);
        let device = self.devices.get_mut(&id).expect("existing device");
        let (x, y) = vector(device, index);
        let magnitude = x.hypot(y);
        if magnitude <= config.deadzone {
            device.stick_blocked[index] = false;
            device.stick_active[index] = false;
        } else if magnitude >= config.deadzone + config.hysteresis {
            device.stick_active[index] = true;
        }
        let direction = if matches!(self.target, Target::Ui { .. })
            && self.observe != Some(id)
            && device.stick_active[index]
            && !device.stick_blocked[index]
        {
            Some(if x.abs() >= y.abs() {
                if x >= 0.0 {
                    Navigation::Right
                } else {
                    Navigation::Left
                }
            } else if y >= 0.0 {
                Navigation::Down
            } else {
                Navigation::Up
            })
        } else {
            None
        };
        if std::mem::replace(&mut device.nav[index], direction) != direction {
            let source = Source::Stick(id, index);
            self.release_navigation(source, now);
            if let Some(action) = direction {
                self.navigate(source, action, now);
            }
        }
    }

    fn stick(&self, index: usize) -> StickConfig {
        if index == 0 {
            self.preset.left_stick
        } else {
            self.preset.right_stick
        }
    }

    fn claim_gamepad(&mut self, id: u64) -> bool {
        if self.gamepad.is_none() {
            self.gamepad = Some(id);
        }
        self.gamepad == Some(id)
    }

    fn update_gamepad(&mut self, id: u64) {
        if !matches!(self.target, Target::Game { .. }) {
            return;
        }
        let device = &self.devices[&id];
        let mut axes = [0.0; 6];
        for index in 0..2 {
            let config = self.stick(index);
            if config.mode == StickMode::Gamepad
                && device.stick_active[index]
                && !device.stick_blocked[index]
            {
                let (x, y) = curved_vector(device, index, config);
                axes[index * 2] = x;
                axes[index * 2 + 1] = y;
            }
            let axis = Axis::LeftTrigger.index() + index;
            let button = if index == 0 {
                Button::LeftTrigger
            } else {
                Button::RightTrigger
            };
            if !device.trigger_blocked[index]
                && self.preset.binding(button) == (Binding::GamepadButton { button })
            {
                axes[axis] = device.axes[axis];
            }
        }
        if self.gamepad != Some(id) && axes.iter().all(|&value| value == 0.0) {
            return;
        }
        if !self.claim_gamepad(id) {
            return;
        }
        for &axis in Axis::ALL {
            if self.gamepad_axes[axis.index()] != axes[axis.index()] {
                self.gamepad_axes[axis.index()] = axes[axis.index()];
                self.out(OutputEvent::Axis(axis, axes[axis.index()]));
            }
        }
    }

    pub fn tick(&mut self, now: Instant) {
        if self
            .devices
            .values()
            .any(|device| !device.held.is_empty() || meaningful_axes(device, &self.preset))
        {
            self.activity(now);
        }
        if let Some(phase) = self
            .home
            .as_ref()
            .filter(|press| press.due <= now)
            .map(|press| press.phase)
        {
            self.finish_home((phase != HomePhase::Between).then_some(HomeAction::ShowHome));
        }
        if self.bottom.idle(now) {
            self.release(|source| matches!(source, Source::Bottom(_)));
            self.event(InputEvent::BottomIdle);
        }
        if !self.main_awake {
            return;
        }
        let elapsed = self
            .last_tick
            .replace(now)
            .map(|last| now.saturating_duration_since(last));
        let Some(elapsed) = elapsed else {
            return;
        };
        if !matches!(self.target, Target::Game { .. })
            || self.preset.mode != OutputMode::KeyboardMouse
        {
            return;
        }
        let seconds = elapsed.min(Duration::from_millis(30)).as_secs_f32();
        let mut strongest: HashMap<StickMode, (f32, f32)> = HashMap::new();
        for (&id, device) in &self.devices {
            if Some(id) == self.observe {
                continue;
            }
            for index in 0..2 {
                let config = self.stick(index);
                if !matches!(config.mode, StickMode::Mouse | StickMode::Scroll)
                    || !device.stick_active[index]
                    || device.stick_blocked[index]
                {
                    continue;
                }
                let (x, y) = curved_vector(device, index, config);
                let candidate = (x * config.speed, y * config.speed);
                let current = strongest.entry(config.mode).or_default();
                if candidate.0.hypot(candidate.1) > current.0.hypot(current.1) {
                    *current = candidate;
                }
            }
        }
        if let Some(&(x, y)) = strongest.get(&StickMode::Mouse) {
            let dx = integrate(&mut self.motion.0, x * seconds);
            let dy = integrate(&mut self.motion.1, y * seconds);
            if dx != 0 || dy != 0 {
                self.out(OutputEvent::Move(dx, dy));
            }
        }
        if let Some(&(x, y)) = strongest.get(&StickMode::Scroll) {
            let horizontal = integrate(&mut self.scroll.0, x * seconds).clamp(-32, 32) as i8;
            let vertical = integrate(&mut self.scroll.1, y * seconds).clamp(-32, 32) as i8;
            if horizontal != 0 || vertical != 0 {
                self.out(OutputEvent::Scroll(horizontal, vertical));
            }
        }
    }
}

fn sanitize_axis(axis: Axis, value: f32) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    value.clamp(if axis.trigger() { 0.0 } else { -1.0 }, 1.0)
}

fn block_device(device: &mut Device, preset: &Preset) {
    device.blocked.extend(&device.held);
    device.nav = [None; 2];
    for (index, config) in [preset.left_stick, preset.right_stick]
        .into_iter()
        .enumerate()
    {
        let (x, y) = vector(device, index);
        device.stick_blocked[index] = x.hypot(y) > config.deadzone;
        device.stick_active[index] = false;
        device.trigger_blocked[index] =
            device.axes[Axis::LeftTrigger.index() + index] > preset.triggers.release;
    }
}

fn trigger_button(axis: Axis) -> Button {
    if axis == Axis::LeftTrigger {
        Button::LeftTrigger
    } else {
        Button::RightTrigger
    }
}

fn vector(device: &Device, index: usize) -> (f32, f32) {
    (device.axes[index * 2], device.axes[index * 2 + 1])
}

fn meaningful_axes(device: &Device, preset: &Preset) -> bool {
    [(0, preset.left_stick), (1, preset.right_stick)]
        .iter()
        .any(|(index, config)| {
            let (x, y) = vector(device, *index);
            x.hypot(y) > config.deadzone + config.hysteresis
        })
        || device.axes[Axis::LeftTrigger.index()] >= preset.triggers.press
        || device.axes[Axis::RightTrigger.index()] >= preset.triggers.press
}

fn curved_vector(device: &Device, index: usize, config: StickConfig) -> (f32, f32) {
    let (x, y) = vector(device, index);
    let magnitude = x.hypot(y);
    if magnitude <= config.deadzone {
        return (0.0, 0.0);
    }
    let scale = ((magnitude.min(1.0) - config.deadzone) / (1.0 - config.deadzone))
        .powf(config.exponent)
        / magnitude;
    (
        x * scale,
        y * scale * if config.invert_y { -1.0 } else { 1.0 },
    )
}

fn integrate(carry: &mut f32, amount: f32) -> i16 {
    let total = *carry + amount;
    let whole = total.trunc() as i16;
    *carry = total - f32::from(whole);
    whole
}

fn navigation(button: Button) -> Option<Navigation> {
    Some(match button {
        Button::South => Navigation::Confirm,
        Button::East => Navigation::Back,
        Button::West => Navigation::Options,
        Button::North => Navigation::Menu,
        Button::Up => Navigation::Up,
        Button::Down => Navigation::Down,
        Button::Left => Navigation::Left,
        Button::Right => Navigation::Right,
        Button::LeftShoulder => Navigation::PreviousTab,
        Button::RightShoulder => Navigation::NextTab,
        Button::LeftTrigger => Navigation::Top,
        _ => return None,
    })
}
