mod arbitration;
mod directions;
mod gestures;
mod mapped;
mod recovery;
mod routing;
use self::routing::Routing;

use crate::{bottom::BottomGate, *};
pub(crate) use mapped::modifier_sample;
use mapped::Action as BindingAction;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const REPEAT_DELAY: Duration = Duration::from_millis(360);
const NAV_REPEAT_INTERVAL: Duration = Duration::from_millis(70);
const KEYBOARD_REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const SYSTEM_REPEAT_INTERVAL: Duration = Duration::from_millis(150);
const DPAD_POINTER_SPEED: f32 = 1000.0;

pub(crate) enum Effect {
    Event(InputEvent),
    // A shortcut can outlive its source inside one physical batch. Keep
    // the press lease until drain, including the other half of a paired Fn.
    Shortcut {
        event: InputEvent,
        lease: SourceLease,
    },
    Output(OutputEvent),
    KeyboardOutput {
        key: Key,
        pressed: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
    Pad(u64, Button),
    Stick(u64, usize),
    StickDirection(u64, usize, usize),
    Bottom(OutputButton),
    Remote,
    Keyboard,
}

impl Source {
    fn belongs(self, device: u64) -> bool {
        matches!(self, Self::Pad(id, _) | Self::Stick(id, _) | Self::StickDirection(id, _, _) if id == device)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Destination {
    Output(OutputButton),
    Navigation(Navigation),
    Keyboard(u64, Navigation),
    System(SystemAction),
    Routed(InputOwner, Navigation),
}

impl Destination {
    fn navigation_event(
        self,
        generation: u64,
        phase: InputPhase,
        pressed_at: Option<Instant>,
    ) -> InputEvent {
        let pressed = matches!(phase, InputPhase::Press | InputPhase::Repeat);
        match self {
            Self::Navigation(action) => InputEvent::Navigate {
                generation,
                action,
                pressed,
            },
            Self::Keyboard(token, action) => InputEvent::KeyboardPad {
                generation,
                token,
                action,
                pressed,
            },
            Self::Routed(owner, action) => InputEvent::Routed {
                generation,
                owner,
                action: RoutedAction::Navigation(action),
                phase,
                pressed_at,
            },
            _ => unreachable!("only navigation can repeat"),
        }
    }

    fn keyboard(self) -> bool {
        matches!(
            self,
            Self::Keyboard(..)
                | Self::Routed(
                    InputOwner {
                        layer: InputLayer::Keyboard,
                        ..
                    },
                    _
                )
        )
    }
}

struct Held {
    source: Source,
    destination: Destination,
    exact_focus: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Controller {
    InputPlumber,
    Standalone(u64),
}

impl Controller {
    fn from_info(info: &DeviceInfo) -> Self {
        match info.path.as_str() {
            "inputplumber:xb360" | "inputplumber:keyboard" => Self::InputPlumber,
            _ => Self::Standalone(info.id),
        }
    }
}

/// Physical state includes reserved buttons, unlike the public ordinary-input mask.
#[derive(Clone, Copy, Default)]
struct Buttons(u32);

impl Buttons {
    fn contains(self, button: Button) -> bool {
        self.0 & (1_u32 << button as u8) != 0
    }

    fn insert(&mut self, button: Button) -> bool {
        let old = self.0;
        self.0 |= 1_u32 << button as u8;
        self.0 != old
    }

    fn remove(&mut self, button: Button) -> bool {
        let old = self.0;
        self.0 &= !(1_u32 << button as u8);
        self.0 != old
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn takes_over(self, quick_hold: bool) -> bool {
        self.contains(Button::Home) || !quick_hold && self.contains(Button::QuickAccess)
    }
}

impl FromIterator<Button> for Buttons {
    fn from_iter<T: IntoIterator<Item = Button>>(buttons: T) -> Self {
        let mut state = Self::default();
        for button in buttons {
            state.insert(button);
        }
        state
    }
}

struct Device {
    controller: Controller,
    keyboard: bool,
    lease: std::sync::Arc<()>,
    quick_press: Option<gestures::QuickPress>,
    available: Buttons,
    held: Buttons,
    blocked: Buttons,
    axes: [f32; 6],
    raw_axes: [i32; 6],
    analog_triggers: [bool; 2],
    trigger_center: [bool; 2],
    fn_active: bool,
    stick_center: [Option<f32>; 2],
    stick_active: [bool; 2],
    stick_directions: [[bool; 4]; 2],
    dpad_pointer: [bool; 4],
    nav: [Option<Navigation>; 2],
    trigger_blocked: [bool; 2],
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RelativeSource {
    Stick(usize),
    Dpad,
}

struct RelativeInput {
    device: u64,
    source: RelativeSource,
    rate: (f32, f32),
}

impl RelativeInput {
    fn prefer_strongest(self, strongest: &mut Option<Self>) {
        if strongest.as_ref().is_none_or(|current| {
            self.rate.0.hypot(self.rate.1) > current.rate.0.hypot(current.rate.1)
        }) {
            *strongest = Some(self);
        }
    }
}

#[derive(Default)]
struct RelativeMotion {
    source: Option<(u64, RelativeSource)>,
    carry: (f32, f32),
}

impl RelativeMotion {
    fn integrate(&mut self, input: RelativeInput, seconds: f32) -> (i16, i16) {
        let source = (input.device, input.source);
        if self.source.replace(source) != Some(source) {
            self.carry = (0.0, 0.0);
        }
        (
            integrate(&mut self.carry.0, input.rate.0 * seconds),
            integrate(&mut self.carry.1, input.rate.1 * seconds),
        )
    }

    fn discard(&mut self, matches: impl FnOnce(u64, RelativeSource) -> bool) {
        if self.source.is_some_and(|(id, source)| matches(id, source)) {
            *self = Self::default();
        }
    }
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
}

pub(crate) struct Engine {
    pub generation: u64,
    pub(crate) focus_seat_sequence: Option<u64>,
    pub pending: bool,
    suspended: bool,
    pub target: Target,
    preset: Preset,
    devices: BTreeMap<u64, Device>,
    holds: Vec<Held>,
    repeat: Option<(Destination, Instant)>,
    routing: Routing,
    keyboard_token: Option<u64>,
    keyboard_pending_until: Option<(Instant, Controller)>,
    latest_keyboard_token: u64,
    keyboard_repeats: [Option<(Destination, Instant)>; 3],
    pub(crate) private_route: crate::worker::GamepadRoute,
    mapped: mapped::Runtime,
    directions: directions::Runtime,
    system_repeats: BTreeMap<SystemAction, Instant>,
    gamepad: Option<u64>,
    gamepad_axes: [f32; 6],
    sidebar: Option<Box<SidebarTimeline>>,
    pub(crate) keys: SystemKeys,
    quick_stamp: Option<Duration>,
    source_time: Option<Instant>,
    double: bool,
    home: Option<HomePress>,
    observe: Option<Observation>,
    direction_recording: bool,
    recording_center: bool,
    latest_observation: u64,
    waiting_neutral: bool,
    remote: arbitration::Arbitration,
    bottom: BottomGate,
    idle_tracking: bool,
    main_awake: bool,
    activity_at: Option<Instant>,
    last_tick: Option<Instant>,
    motion: RelativeMotion,
    scroll: RelativeMotion,
    pub effects: Vec<Effect>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            generation: 0,
            focus_seat_sequence: None,
            pending: false,
            suspended: false,
            target: Target::Disabled,
            preset: Preset::desktop(),
            devices: BTreeMap::new(),
            holds: Vec::new(),
            repeat: None,
            routing: Routing::default(),
            keyboard_token: None,
            keyboard_pending_until: None,
            latest_keyboard_token: 0,
            keyboard_repeats: [None; 3],
            private_route: crate::worker::GamepadRoute::default(),
            mapped: mapped::Runtime::default(),
            directions: directions::Runtime::default(),
            system_repeats: BTreeMap::new(),
            gamepad: None,
            gamepad_axes: [0.0; 6],
            sidebar: None,
            keys: SystemKeys::Generic,
            quick_stamp: None,
            source_time: None,
            double: true,
            home: None,
            observe: None,
            direction_recording: false,
            recording_center: false,
            latest_observation: 0,
            waiting_neutral: false,
            remote: Default::default(),
            bottom: BottomGate::default(),
            idle_tracking: false,
            main_awake: true,
            activity_at: None,
            last_tick: None,
            motion: RelativeMotion::default(),
            scroll: RelativeMotion::default(),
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

    fn emit_hold(&mut self, destination: Destination, phase: InputPhase, exact_focus: bool) {
        let pressed = phase == InputPhase::Press;
        match destination {
            Destination::Output(OutputButton::Key(key)) if exact_focus => {
                self.effects.push(Effect::KeyboardOutput { key, pressed });
            }
            Destination::Output(button) => self.out(OutputEvent::Button(button, pressed)),
            Destination::Navigation(_) | Destination::Keyboard(..) | Destination::Routed(..) => {
                let pressed_at = if pressed { self.source_time } else { None };
                self.event(destination.navigation_event(self.generation, phase, pressed_at));
            }
            Destination::System(action) if pressed => self.emit_system(action),
            Destination::System(_) => (),
        }
    }

    fn system_event(&self, action: SystemAction) -> Option<InputEvent> {
        let generation = self.generation;
        if self.mapped_mode() {
            let request = self.private_route.request.filter(|_| {
                self.mapped.active
                    || action == SystemAction::ToggleKeyboard && self.keyboard_intercepting()
            })?;
            Some(InputEvent::MappedSystem {
                generation,
                request,
                action,
            })
        } else {
            Some(InputEvent::System { generation, action })
        }
    }

    fn emit_system(&mut self, action: SystemAction) {
        if let Some(event) = self.system_event(action) {
            self.event(event);
        }
    }

    fn toggle_keyboard(&mut self, source: Source, device: u64, now: Instant) {
        if self.keyboard_pending_until.is_some() || self.observe.is_some() {
            return;
        }
        if self.keyboard_intercepting() {
            // A partially captured pad cannot combine a foreground modifier
            // with a keyboard key, or close the keyboard from the background.
            if !self.keyboard_captured()
                && !self.source_owner(source).is_some_and(|owner| {
                    owner.layer == InputLayer::Keyboard
                        && (!self.devices[&device].fn_active
                            || self.modifier_held(device, Some(owner)))
                })
            {
                return;
            }
        } else {
            if !self.owns_pad() {
                return;
            }
            self.reset_pad_gate();
            self.invalidate_directions(false);
            self.keyboard_pending_until = Some((
                now + KEYBOARD_REQUEST_TIMEOUT,
                self.devices[&device].controller,
            ));
        }
        self.emit_system(SystemAction::ToggleKeyboard);
    }

    fn end_keyboard_request(&mut self) {
        self.directions.keyboard = None;
        if self.keyboard_pending_until.take().is_some() {
            self.reset_pad_gate();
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
        let existing = self
            .holds
            .iter()
            .find(|held| held.destination == destination);
        let exact_focus = existing.map_or(
            matches!(
                source,
                Source::Keyboard | Source::Bottom(OutputButton::Key(_))
            ),
            |held| held.exact_focus,
        );
        let already = existing.is_some();
        self.holds.push(Held {
            source,
            destination,
            exact_focus,
        });
        if !already {
            self.emit_hold(destination, InputPhase::Press, exact_focus);
        }
    }

    fn release(&mut self, remove: impl Fn(Source) -> bool) {
        self.end_holds_if(|source, _| remove(source), false);
    }

    fn cancel(&mut self, remove: impl Fn(Source) -> bool) {
        self.end_holds_if(|source, _| remove(source), true);
    }

    fn end_holds_if(
        &mut self,
        remove: impl Fn(Source, &BTreeMap<u64, Device>) -> bool,
        cancelled: bool,
    ) {
        // Reverse physical binding order so a chord releases its base key first.
        for index in (0..self.holds.len()).rev() {
            if !remove(self.holds[index].source, &self.devices) {
                continue;
            }
            let Held {
                destination,
                exact_focus,
                ..
            } = self.holds.remove(index);
            if !self
                .holds
                .iter()
                .any(|held| held.destination == destination)
            {
                if self.repeat.is_some_and(|(active, _)| active == destination) {
                    self.repeat = None;
                }
                if let Destination::System(action) = destination {
                    self.system_repeats.remove(&action);
                }
                if destination.keyboard() {
                    for slot in &mut self.keyboard_repeats {
                        if slot.is_some_and(|(active, _)| active == destination) {
                            *slot = None;
                        }
                    }
                }
                let phase = if cancelled {
                    InputPhase::Cancel
                } else {
                    InputPhase::Release
                };
                self.emit_hold(destination, phase, exact_focus);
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

    pub(crate) fn can_route_gamepad(&self) -> bool {
        !self.pending
            && self.preset.mode.private_gamepad()
            && matches!(self.target, Target::Game { .. })
    }

    pub(crate) fn private_fn_held(&self) -> bool {
        self.devices.iter().any(|(&id, device)| {
            self.mapped.includes(id)
                && (device.fn_active || self.modifier().is_some_and(|b| device.held.contains(b)))
        })
    }

    pub(crate) fn wants_private_gamepad(&self) -> bool {
        self.can_route_gamepad()
            && self.private_pad_allowed()
            && self.main_awake
            && self.keyboard_token.is_none()
            && self.keyboard_pending_until.is_none()
            && !self.devices.iter().any(|(&id, device)| {
                self.mapped.includes(id)
                    && (self.observing(id)
                        || device
                            .held
                            .takes_over(device.keyboard && self.keys.quick_hold()))
            })
    }

    pub(crate) fn private_gamepad_released(&self) -> bool {
        self.devices
            .iter()
            .all(|(&id, device)| device.held.is_empty() || !self.mapped.includes(id))
    }

    pub fn keyboard_captured(&self) -> bool {
        self.keyboard_token.is_some()
    }

    pub(crate) fn hold_keyboard_request(&mut self, now: Instant) {
        if let Some((until, _)) = &mut self.keyboard_pending_until {
            *until = now + KEYBOARD_REQUEST_TIMEOUT;
        }
    }

    fn clear_keyboard_capture(&mut self, notify: bool) {
        if let Some(token) = self.keyboard_token.take() {
            self.reset_pad_gate();
            if notify {
                self.event(InputEvent::KeyboardPadReset {
                    generation: self.generation,
                    token,
                });
            }
        }
    }

    pub fn keyboard_capture(&mut self, generation: u64, token: u64) -> bool {
        if generation != self.generation || self.routing.routes.is_some() {
            return false;
        }
        if token == 0 {
            if self.keyboard_captured() || self.keyboard_pending_until.is_some() {
                self.routing.capture_changed(Instant::now());
            }
            self.end_keyboard_request();
            self.clear_keyboard_capture(false);
            return true;
        }
        if !self.main_awake || self.pending || self.target == Target::Disabled {
            return false;
        }
        if self.keyboard_token == Some(token) {
            return true;
        }
        if !self.can_start_keyboard_capture(self.target, token) {
            return false;
        }
        self.routing.capture_changed(Instant::now());
        self.start_keyboard_capture(token);
        true
    }

    fn can_start_keyboard_capture(&self, target: Target, token: u64) -> bool {
        self.routing.routes.is_none()
            && self.main_awake
            && target != Target::Disabled
            && token > self.latest_keyboard_token
    }

    fn start_keyboard_capture(&mut self, token: u64) {
        self.cancel_direction_recording();
        self.observe = None;
        self.keyboard_pending_until = None;
        self.invalidate_directions(false);
        self.reset_pad_gate();
        self.keyboard_token = Some(token);
        self.latest_keyboard_token = token;
    }

    fn reset_pad_gate(&mut self) {
        self.repeat = None;
        // A keyboard shortcut fences the controller only. A bottom mouse
        // press can own the same output until its own contact terminates.
        self.cancel(|source| {
            matches!(
                source,
                Source::Pad(..) | Source::Stick(..) | Source::StickDirection(..)
            )
        });
        self.neutralize_gamepad();
        self.gamepad = None;
        self.mapped.axes = [0; 6];
        self.motion = RelativeMotion::default();
        self.scroll = RelativeMotion::default();
        self.last_tick = None;
        for device in self.devices.values_mut() {
            let pass_globals =
                [Button::Home, Button::QuickAccess].map(|button| !device.blocked.contains(button));
            let quick = device.quick_press.take();
            block_device(device, &self.preset);
            device.quick_press = quick;
            for (button, pass) in [Button::Home, Button::QuickAccess]
                .into_iter()
                .zip(pass_globals)
            {
                if pass {
                    device.blocked.remove(button);
                }
            }
        }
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
        if repeating {
            self.resume_direction(now);
        }
    }

    fn resume_direction(&mut self, now: Instant) {
        if self.repeat.is_none() {
            self.repeat = self
                .holds
                .iter()
                .rev()
                .find_map(|held| match held.destination {
                    Destination::Navigation(action)
                    | Destination::Keyboard(_, action)
                    | Destination::Routed(_, action)
                        if Self::direction(action) =>
                    {
                        Some((held.destination, now + REPEAT_DELAY))
                    }
                    _ => None,
                });
        }
    }

    fn navigate(&mut self, source: Source, action: Navigation, now: Instant) {
        let destination = self.navigation_destination(source, action);
        self.hold(source, destination);
        if Self::direction(action) {
            if self.repeat.is_none_or(|(active, _)| active != destination) {
                self.repeat = Some((destination, now + REPEAT_DELAY));
            }
        } else if !destination.keyboard() {
            self.repeat = None;
        } else {
            let slot = match action {
                Navigation::Options => 0,
                Navigation::PreviousTab => 1,
                Navigation::NextTab => 2,
                _ => return,
            };
            self.keyboard_repeats[slot].get_or_insert((destination, now + REPEAT_DELAY));
        }
    }

    fn navigation_destination(&self, source: Source, action: Navigation) -> Destination {
        if self.routing.routes.is_some() {
            return Destination::Routed(
                self.source_owner(source).expect("admitted control"),
                action,
            );
        }
        self.keyboard_token
            .map_or(Destination::Navigation(action), |token| {
                Destination::Keyboard(token, action)
            })
    }

    /// Poll after physical releases. A stalled loop must never replay a backlog.
    pub fn repeat_navigation(&mut self, now: Instant) {
        for (destination, due) in self
            .keyboard_repeats
            .iter_mut()
            .chain([&mut self.repeat])
            .flatten()
        {
            if now >= *due {
                self.effects
                    .push(Effect::Event(destination.navigation_event(
                        self.generation,
                        InputPhase::Repeat,
                        None,
                    )));
                *due = now + NAV_REPEAT_INTERVAL;
            }
        }
    }

    pub(crate) fn disconnect_all(&mut self, now: Instant) {
        while let Some((&device, _)) = self.devices.first_key_value() {
            self.physical(PhysicalEvent::Disconnect { device }, now);
        }
    }

    pub fn close_gate(&mut self) {
        self.cancel_direction_recording();
        self.invalidate_directions(false);
        self.cancel_contacts(|_, _| true);
        self.observe = None;
        self.revoke_mapped(false);
        self.keyboard_pending_until = None;
        self.clear_keyboard_capture(true);
        self.suspended = false;
        self.repeat = None;
        self.cancel(|_| true);
        self.neutralize_gamepad();
        self.gamepad = None;
        self.home = None;
        self.motion = RelativeMotion::default();
        self.scroll = RelativeMotion::default();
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
        self.directions.table = None;
        self.directions.version = 0;
        self.routing = Routing::default();
        self.latest_keyboard_token = 0;
        self.pending = true;
        true
    }

    pub fn confirm_focus(
        &mut self,
        generation: u64,
        target: Target,
        preset: Preset,
        keyboard_capture: Option<u64>,
    ) -> Result<(), &'static str> {
        if !self.pending || generation != self.generation {
            return Ok(());
        }
        if keyboard_capture.is_some_and(|token| !self.can_start_keyboard_capture(target, token)) {
            return Err("keyboard capture is unavailable for the confirmed target");
        }
        self.store_preset(preset);
        if let Some(token) = keyboard_capture {
            self.start_keyboard_capture(token);
            self.event(InputEvent::KeyboardCaptureReady { generation, token });
        } else {
            for device in self.devices.values_mut() {
                block_device(device, &self.preset);
            }
        }
        self.target = target;
        self.pending = false;
        if let Some(routes) = self
            .routing
            .routes
            .as_ref()
            .filter(|_| target != Target::Disabled)
        {
            self.event(InputEvent::RoutesReady {
                generation,
                revision: routes.revision,
            });
        }
        self.event(InputEvent::FocusReady { generation });
        Ok(())
    }

    pub fn suspend_controls(&mut self) {
        self.pending = false;
        self.suspended = true;
    }

    fn store_preset(&mut self, preset: Preset) {
        self.invalidate_directions(false);
        self.mapped = mapped::Runtime {
            rules: (preset.mode == OutputMode::MappedXbox)
                .then(|| Box::new(mapped::Rules::compile(&preset))),
            ..mapped::Runtime::default()
        };
        self.preset = preset;
    }

    pub fn apply_preset(&mut self, preset: Preset, target: Target) {
        self.store_preset(preset);
        for device in self.devices.values_mut() {
            block_device(device, &self.preset);
        }
        self.target = target;
    }

    pub fn configure(&mut self, command: InputCommand, now: Instant) {
        match command {
            InputCommand::SetDirections {
                generation,
                version,
                table,
            } if generation == self.generation => {
                self.install_directions(version, table);
            }
            InputCommand::CancelDirectionKeyboard { token } => {
                self.cancel_direction_keyboard(token)
            }
            InputCommand::RecordSidebarBanner { changed_at, banner } => self
                .sidebar
                .get_or_insert_with(Default::default)
                .record(changed_at, banner),
            InputCommand::SetDoubleClick(enabled) => {
                if self.double != enabled {
                    self.home = None;
                }
                self.double = enabled;
            }
            InputCommand::SetRoutes { generation, routes } if generation == self.generation => {
                self.install_routes(routes, now)
            }
            InputCommand::Contact {
                generation,
                revision,
                contact,
                phase,
            } if generation == self.generation => self.contact(revision, contact, phase),
            InputCommand::StartObservation {
                generation,
                observation,
            } if generation == self.generation => self.start_observation(observation),
            InputCommand::StartDirectionRecording {
                generation,
                observation,
            } if generation == self.generation => self.start_direction_recording(observation),
            InputCommand::StopObservation(observation) => self.stop_observation(observation),
            InputCommand::ObserveDevice(device) if self.latest_observation == 0 => {
                self.change_observation(device.map(|device| Observation {
                    device,
                    generation: 0,
                }));
            }
            InputCommand::SetBottomTimeout(seconds) => self.bottom.set_timeout(seconds, now),
            InputCommand::SetIdleTracking(enabled) => {
                self.idle_tracking = enabled;
                self.activity_at = None;
            }
            InputCommand::SetMainAwake(awake) => {
                self.main_awake = awake;
                if !awake {
                    self.cancel_direction_recording();
                    self.invalidate_directions(false);
                    self.cancel_contacts(|_, _| true);
                    self.bottom.invalidate();
                    self.observe = None;
                    self.keyboard_pending_until = None;
                    self.clear_keyboard_capture(true);
                    self.cancel(|_| true);
                    self.neutralize_gamepad();
                    self.home = None;
                    self.motion = RelativeMotion::default();
                    self.scroll = RelativeMotion::default();
                    self.last_tick = None;
                    for device in self.devices.values_mut() {
                        block_device(device, &self.preset);
                    }
                }
                self.event(InputEvent::MainGate { awake });
            }
            InputCommand::SetBottomState(state) => {
                self.cancel_contacts(|c, _| c.screen() == Screen::Bottom);
                self.release(|source| matches!(source, Source::Bottom(_)));
                if let Some(request) = self.bottom.set_state(state, now) {
                    self.event(InputEvent::BottomWake { request });
                }
            }
            InputCommand::BottomContacts {
                generation,
                sequence,
                count,
                editor,
            } if generation == self.generation => {
                if count > 0 {
                    self.activity(now);
                }
                let permitted = self.target != Target::Disabled && self.main_awake;
                let prior = self.bottom.accepted();
                if let Some(request) = self.bottom.contacts(sequence, count, permitted, now) {
                    self.event(InputEvent::BottomWake { request });
                }
                if let Some(group) = prior.filter(|&group| !self.bottom.accepts(group)) {
                    self.cancel_contacts(|c, _| c.bottom_group == Some(group));
                    self.release(|source| matches!(source, Source::Bottom(_)));
                }
                // Keep contact and release in the same FIFO. A later contact
                // must not overtake a fast typist's previous key.
                if let Some(token) = editor.filter(|_| {
                    count == 1
                        && permitted
                        && !self.pending
                        && self.bottom_allowed()
                        && self.bottom.accepts(sequence)
                }) {
                    self.event(InputEvent::BottomEditorContact {
                        generation,
                        sequence,
                        token,
                    });
                }
            }
            InputCommand::BottomBrightness { request, restored } => {
                self.bottom.brightness(request, restored, now)
            }
            InputCommand::RoutedKey {
                generation,
                revision,
                key,
                ctrl,
                alt,
                shift,
            } if generation == self.generation
                && self
                    .routing
                    .routes
                    .as_ref()
                    .is_some_and(|r| r.revision == revision)
                && self.main_awake
                && !self.pending
                && self.target != Target::Disabled
                && self.bottom_allowed() =>
            {
                self.type_key(key, ctrl, alt, shift)
            }
            InputCommand::TouchKey {
                generation,
                key,
                ctrl,
                alt,
                shift,
            } if generation == self.generation
                && !self.suspended
                && self.routing.routes.is_none()
                && self.main_awake
                && !self.pending
                && self.target != Target::Disabled =>
            {
                self.type_key(key, ctrl, alt, shift)
            }
            InputCommand::BottomAction {
                generation,
                sequence,
                action,
            } if generation == self.generation
                && self.target != Target::Disabled
                && self.main_awake
                && self.bottom_allowed()
                && self.bottom.accepts(sequence) =>
            {
                self.bottom_action(action)
            }
            InputCommand::BottomEditorKey {
                generation,
                sequence,
                token,
                key,
                ctrl,
                alt,
                shift,
            } if generation == self.generation
                && self.target != Target::Disabled
                && !self.pending
                && self.main_awake
                && self.bottom_allowed()
                && self.bottom.accepts(sequence) =>
            {
                self.event(InputEvent::BottomEditorKey {
                    generation,
                    sequence,
                    token,
                    key,
                    ctrl,
                    alt,
                    shift,
                });
            }
            _ => (),
        }
    }

    fn type_key(&mut self, key: Key, ctrl: bool, alt: bool, shift: bool) {
        // One atomic tap. Do not release keys still held by another source.
        for key in [
            ctrl.then_some(Key::Control),
            alt.then_some(Key::Alt),
            shift.then_some(Key::Shift),
            Some(key),
        ]
        .into_iter()
        .flatten()
        {
            self.hold(
                Source::Keyboard,
                Destination::Output(OutputButton::Key(key)),
            );
        }
        self.release(|source| source == Source::Keyboard);
    }

    fn bottom_action(&mut self, action: BottomAction) {
        // The bottom contact is already authorized. While the private pad
        // is paused it can surrender a held output but cannot start a new one.
        if matches!(self.target, Target::Game { .. })
            && (self.preset.mode == OutputMode::Gamepad
                || self.mapped_mode() && !self.mapped.active && !self.keyboard_intercepting())
            && !matches!(
                action,
                BottomAction::Key { pressed: false, .. }
                    | BottomAction::MouseButton { pressed: false, .. }
            )
        {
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
        let control_edge = matches!(
            event,
            PhysicalEvent::Button { .. } | PhysicalEvent::Axis { .. }
        );
        let was_moving = control_edge && self.continuous_game_output();
        match event {
            PhysicalEvent::ReportGroup(report) => self.direction_report(report),
            PhysicalEvent::ReadBefore { device, stamp } => self.settle_quick(device, stamp, now),
            PhysicalEvent::QuickEdge {
                device,
                at,
                pressed,
                stamp,
            } => {
                self.quick_stamp = Some(stamp);
                self.physical(
                    PhysicalEvent::Timed {
                        device,
                        at,
                        sample: DeviceSample::Button {
                            button: Button::QuickAccess,
                            pressed,
                        },
                    },
                    now,
                );
                self.quick_stamp = None;
            }
            PhysicalEvent::Timed { device, at, sample }
            | PhysicalEvent::Buffered { device, at, sample } => {
                if self.consume_old_sample(&event) {
                    return;
                }
                self.source_time =
                    (matches!(event, PhysicalEvent::Timed { .. }) && at <= now).then_some(at);
                self.physical(
                    match sample {
                        DeviceSample::Button { button, pressed } => PhysicalEvent::Button {
                            device,
                            button,
                            pressed,
                        },
                        DeviceSample::Axis {
                            axis,
                            raw,
                            normalized,
                        } => PhysicalEvent::Axis {
                            device,
                            axis,
                            raw,
                            normalized,
                        },
                    },
                    now,
                );
                self.source_time = None;
            }
            PhysicalEvent::NativeControl { .. }
            | PhysicalEvent::MappedFrameStart { .. }
            | PhysicalEvent::MappedFrameEnd { .. } => {}
            PhysicalEvent::LocalActivity { active, coverage } => {
                if self.idle_tracking {
                    self.event(InputEvent::ActivityCoverage(coverage));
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
                let controller = Controller::from_info(&info);
                if controller == Controller::InputPlumber {
                    if let Some((&peer, _)) = self
                        .devices
                        .iter()
                        .find(|(_, device)| device.controller == controller)
                    {
                        if self.observing(peer) {
                            self.cancel_direction_recording();
                            self.observe = None;
                        }
                        self.stop_controller(peer);
                    }
                }
                let mut device = Device {
                    controller,
                    keyboard: info.path == "inputplumber:keyboard",
                    lease: std::sync::Arc::new(()),
                    quick_press: None,
                    available: info.buttons.iter().copied().collect(),
                    held: held.into_iter().collect(),
                    blocked: Buttons::default(),
                    axes,
                    raw_axes: [0; 6],
                    analog_triggers: [Axis::LeftTrigger, Axis::RightTrigger]
                        .map(|axis| info.axes.contains(&axis)),
                    trigger_center: [false; 2],
                    fn_active: false,
                    stick_center: [None; 2],
                    stick_active: [false; 2],
                    stick_directions: [[false; 4]; 2],
                    dpad_pointer: [false; 4],
                    nav: [None; 2],
                    trigger_blocked: [false; 2],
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
            PhysicalEvent::Resynchronized {
                device: id,
                held,
                mut axes,
            } => {
                self.invalidate_directions(false);
                // A snapshot cannot renew either half of a paired chord.
                // Verified level-only Xbox recovery consumes its snapshot earlier.
                self.stop_controller(id);
                self.cancel_contacts(|c, _| c.device == id);
                if self.observing(id) {
                    let lost = self.observe;
                    self.change_observation(None);
                    if let Some(observation) = lost.filter(|o| o.generation != 0) {
                        self.event(InputEvent::ObservationLost(observation));
                    }
                }
                if let Some(device) = self.devices.get_mut(&id) {
                    for &axis in Axis::ALL {
                        axes[axis.index()] = sanitize_axis(axis, axes[axis.index()]);
                    }
                    device.held = held.into_iter().collect();
                    for axis in [Axis::LeftTrigger, Axis::RightTrigger] {
                        if axes[axis.index()] >= self.preset.triggers.press {
                            device.held.insert(trigger_button(axis));
                        }
                    }
                    device.axes = axes;
                    device.raw_axes.fill(0);
                    block_device(device, &self.preset);
                }
            }
            PhysicalEvent::Disconnect { device } => {
                if self.managed_controller(device) {
                    self.invalidate_directions(false);
                }
                self.cancel_contacts(|c, _| c.device == device);
                if !self.devices.contains_key(&device) {
                    return;
                }
                self.end_keyboard_request();
                self.clear_keyboard_capture(true);
                self.stop_controller(device);
                if self.observing(device) {
                    self.cancel_direction_recording();
                    self.observe = None;
                }
                self.devices.remove(&device);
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
        if control_edge && !was_moving && self.continuous_game_output() {
            // Idle waits can be much longer than a motion tick. Start timing
            // a new gesture at its edge so it cannot integrate that idle time.
            self.last_tick = Some(now);
        }
    }

    // The verified InputPlumber keyboard and Xbox nodes belong to one handheld.
    fn shares_controller(&self, first: u64, second: u64) -> bool {
        first == second
            || matches!(
                (self.devices.get(&first), self.devices.get(&second)),
                (Some(first), Some(second)) if first.controller == second.controller
            )
    }

    fn observing(&self, id: u64) -> bool {
        self.observe
            .is_some_and(|observed| self.shares_controller(observed.device, id))
    }

    pub(crate) fn managed_controller(&self, id: u64) -> bool {
        self.devices
            .get(&id)
            .is_some_and(|d| d.controller == Controller::InputPlumber)
    }

    // A recovered level on one node has no ordering relative to edges on
    // the other. Reconcile held buttons before resetting the pair, without
    // converting those levels to fresh shortcut presses. Keep raw reports
    // for the backend's independent release and centering barrier.
    pub(crate) fn recover_managed_pair(
        &mut self,
        id: u64,
        batch: &mut crate::worker::Batch,
        recovered_axes: Option<[i32; 6]>,
    ) -> bool {
        if recovered_axes.is_some_and(|raw| self.restore_xbox(id, batch, raw)) {
            return false;
        }
        batch.retain(|event| {
            let (device, button, pressed) = match event {
                Ok(PhysicalEvent::QuickEdge {
                    device, pressed, ..
                }) => (*device, Button::QuickAccess, *pressed),
                Ok(event) => match event.sample() {
                    Some((device, DeviceSample::Button { button, pressed })) => {
                        (device, button, pressed)
                    }
                    _ => return true,
                },
                _ => return true,
            };
            if !self.shares_controller(id, device) {
                return true;
            }
            let peer = self.devices.get_mut(&device).expect("connected pair");
            if pressed {
                peer.held.insert(button);
            } else {
                peer.held.remove(button);
            }
            false
        });
        self.stop_controller(id);
        // A previous shortcut may still be waiting for rumble teardown.
        if matches!(
            self.keyboard_pending_until,
            Some((_, Controller::InputPlumber))
        ) {
            self.keyboard_pending_until = None;
            self.effects.retain(|effect| {
                !matches!(
                    effect,
                    Effect::Event(
                        InputEvent::System {
                            action: SystemAction::ToggleKeyboard,
                            ..
                        } | InputEvent::MappedSystem {
                            action: SystemAction::ToggleKeyboard,
                            ..
                        }
                    )
                )
            });
        }
        true
    }

    fn stop_controller(&mut self, id: u64) {
        if self.managed_controller(id) {
            self.invalidate_directions(false);
        }
        let sources: Vec<_> = self
            .devices
            .keys()
            .copied()
            .filter(|other| self.shares_controller(id, *other))
            .collect();
        self.cancel(|source| sources.iter().any(|&id| source.belongs(id)));
        if self.gamepad.is_some_and(|owner| sources.contains(&owner)) {
            self.gamepad = None;
            self.neutralize_gamepad();
        }
        if self
            .home
            .as_ref()
            .is_some_and(|home| sources.contains(&home.device))
        {
            self.home = None;
        }
        self.motion.discard(|id, _| sources.contains(&id));
        self.scroll.discard(|id, _| sources.contains(&id));
        for id in sources {
            let device = self.devices.get_mut(&id).expect("existing device");
            device.lease = std::sync::Arc::new(());
            block_device(device, &self.preset);
        }
    }

    fn update_fn(&mut self, id: u64, button: Button) {
        let controller = self.devices[&id].controller;
        let mapped = self.mapped_mode();
        if mapped && !self.mapped.includes(id) {
            return;
        }
        let active = self.devices.iter().any(|(&id, device)| {
            device.controller == controller
                && (!mapped || self.mapped.includes(id))
                && device.held.contains(button)
                && !device.blocked.contains(button)
        });
        let game_sticks = [self.game_axis(Axis::LeftX), self.game_axis(Axis::RightX)];
        let mut changed_sticks = Vec::new();
        for (&id, device) in &mut self.devices {
            if device.controller != controller
                || device.fn_active == active
                || mapped && !self.mapped.includes(id)
            {
                continue;
            }
            let was_active = std::mem::replace(&mut device.fn_active, active);
            if self.keyboard_token.is_some()
                || !matches!(self.target, Target::Game { .. })
                || !self.preset.mode.game_mappings()
            {
                continue;
            }
            if mapped {
                for (index, axis) in [Axis::LeftTrigger, Axis::RightTrigger]
                    .into_iter()
                    .enumerate()
                {
                    let before = self.mapped.analog_target(trigger_button(axis), was_active);
                    let after = self.mapped.analog_target(trigger_button(axis), active);
                    if before != after
                        && device.analog_triggers[index]
                        && device.raw_axes[axis.index()] != 0
                    {
                        device.trigger_center[index] = true;
                    }
                }
            }
            for (index, game_stick) in game_sticks.iter().enumerate() {
                if !game_stick {
                    continue;
                }
                let before = self.preset.stick_for_layer(index, was_active);
                let after = self.preset.stick_for_layer(index, active);
                if before.mode == StickMode::Directions
                    && after.mode == StickMode::Directions
                    && before.deadzone == after.deadzone
                    && before.hysteresis == after.hysteresis
                    && before.invert_y == after.invert_y
                {
                    let old = self.preset.directions_for_layer(index, was_active);
                    let new = self.preset.directions_for_layer(index, active);
                    // Keep the physical hysteresis bits set even for disabled
                    // directions. Only a fresh crossing can press the new action.
                    for (dir, held) in device.stick_directions[index].iter().enumerate() {
                        if *held && old[dir] != new[dir] {
                            changed_sticks.push(Source::StickDirection(id, index, dir));
                        }
                    }
                    continue;
                }
                let same_output = if mapped
                    && before.mode == StickMode::Gamepad
                    && after.mode == StickMode::Gamepad
                {
                    let source = StickSide::from_right(index != 0);
                    let prev = self.preset.xbox_stick_for_layer(source, was_active);
                    let next = self.preset.xbox_stick_for_layer(source, active);
                    prev == next && (!prev.adjusted || before == after)
                } else {
                    before == after
                };
                if same_output {
                    continue;
                }
                for (dir, held) in device.stick_directions[index].iter().enumerate() {
                    if *held {
                        changed_sticks.push(Source::StickDirection(id, index, dir));
                    }
                }
                block_stick(device, index, before.deadzone.min(after.deadzone));
                if mapped {
                    device.raw_axes[index * 2..index * 2 + 2].fill(0);
                }
                self.motion
                    .discard(|source, kind| source == id && kind == RelativeSource::Stick(index));
                self.scroll
                    .discard(|source, kind| source == id && kind == RelativeSource::Stick(index));
            }
        }
        if !changed_sticks.is_empty() {
            self.release(|source| changed_sticks.contains(&source));
        }
    }

    fn button(&mut self, id: u64, button: Button, pressed: bool, now: Instant) {
        let observing = self.observing(id);
        let owner = self.source_owner(Source::Pad(id, button));
        let Some(device) = self.devices.get_mut(&id) else {
            return;
        };
        let changed = if pressed {
            device.held.insert(button)
        } else {
            device.held.remove(button)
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
                || (observing || owner.is_none() || self.keyboard_pending_until.is_some())
                    && !button.reserved()
                || match button {
                    Button::LeftTrigger => device.trigger_blocked[0] || device.trigger_center[0],
                    Button::RightTrigger => device.trigger_blocked[1] || device.trigger_center[1],
                    _ => false,
                };
            if blocked {
                device.blocked.insert(button);
            }
            blocked
        } else {
            device.blocked.remove(button)
        };
        let fn_layer = device.fn_active;
        if !pressed
            && button
                .dpad_index()
                .is_some_and(|index| std::mem::take(&mut device.dpad_pointer[index]))
        {
            self.motion
                .discard(|source, kind| source == id && kind == RelativeSource::Dpad);
        }
        if observing && pressed && button.reserved() {
            self.cancel_direction_recording();
        }
        if observing {
            self.observe_sample(id, DeviceSample::Button { button, pressed });
        }
        if self.direction_button(id, button, pressed, blocked, now) {
            return;
        }
        if blocked {
            return;
        }
        if button == Button::Home {
            self.home_button(id, pressed, now);
        } else if button == Button::QuickAccess {
            self.quick_button(id, pressed);
        } else if pressed && button == Button::Extra && self.chassis_extra(id, owner, fn_layer) {
            // A chassis press owns the key through release, including after a
            // layer change. Never release a game modifier that did not start.
            self.devices.get_mut(&id).unwrap().blocked.insert(button);
        } else if self.modifier() == Some(button)
            && owner
                .is_some_and(|o| matches!(o.layer, InputLayer::Foreground | InputLayer::Keyboard))
        {
            self.update_fn(id, button);
        } else if pressed {
            let source = Source::Pad(id, button);
            let owner = owner.expect("unowned ordinary buttons are blocked");
            if owner.layer != InputLayer::Foreground
                || self.keyboard_captured()
                || matches!(self.target, Target::Ui { .. })
            {
                if let Some(action) = self.ui_shortcut(id, button, fn_layer, owner) {
                    self.bind_action(source, action, now);
                } else if let Some(action) = navigation(button) {
                    self.navigate(source, action, now);
                }
            } else if self.mapped_mode() {
                if self.mapped_input(id) {
                    let action = self.mapped.button(button, fn_layer);
                    let analog = match button {
                        Button::LeftTrigger => self.devices[&id].analog_triggers[0],
                        Button::RightTrigger => self.devices[&id].analog_triggers[1],
                        _ => false,
                    };
                    if !analog || self.mapped.analog_target(button, fn_layer).is_none() {
                        self.bind_action(source, action, now);
                    }
                }
            } else {
                let action = BindingAction::button(&self.preset, button, fn_layer);
                if !matches!(action, BindingAction::Hold(OutputButton::Gamepad(_)))
                    || self.claim_gamepad(id)
                {
                    self.bind_action(source, action, now);
                }
            }
        } else {
            self.release_navigation(Source::Pad(id, button), now);
        }
    }

    pub(crate) fn modifier(&self) -> Option<Button> {
        if matches!(self.target, Target::Ui { .. }) {
            Some(SystemKeys::UI_MODIFIER)
        } else {
            self.preset.fn_button
        }
    }

    fn modifier_held(&self, id: u64, owner: Option<InputOwner>) -> bool {
        self.modifier().is_some_and(|modifier| {
            self.devices.iter().any(|(&other, device)| {
                self.shares_controller(id, other)
                    && (!self.mapped_mode() || self.mapped.includes(other))
                    && device.held.contains(modifier)
                    && owner.is_none_or(|owner| {
                        !device.blocked.contains(modifier)
                            && self.source_owner(Source::Pad(other, modifier)) == Some(owner)
                    })
            })
        })
    }

    // A UI target owns its own modifier and receives only explicit Fn shortcuts.
    // The keyboard over a game uses that game's effective close binding.
    fn ui_shortcut(
        &self,
        id: u64,
        button: Button,
        fn_layer: bool,
        owner: InputOwner,
    ) -> Option<BindingAction> {
        if !matches!(owner.layer, InputLayer::Foreground | InputLayer::Keyboard) {
            return None;
        }
        let keyboard = owner.layer == InputLayer::Keyboard || self.keyboard_captured();
        let overlay = self.preset.fn_bindings.get(&button);
        if !fn_layer
            && keyboard
            && overlay.is_some_and(Binding::shortcut)
            && self.modifier_held(id, None)
        {
            // The old Fn is fenced. A second edge must not type or navigate.
            return Some(BindingAction::Disabled);
        }
        let binding = fn_layer.then_some(overlay).flatten().or_else(|| {
            if matches!(self.target, Target::Game { .. }) {
                self.preset.bindings.get(&button)
            } else {
                None
            }
        })?;
        match binding {
            Binding::System {
                action: SystemAction::ToggleKeyboard,
            } if !self.mapped_mode() || self.mapped.includes(id) => Some(binding.into()),
            Binding::System {
                action: SystemAction::SwitchApplication { .. } | SystemAction::RemoteInput,
            } if !keyboard => Some(binding.into()),
            Binding::Disabled if !keyboard => Some(BindingAction::Disabled),
            _ if fn_layer && binding.shortcut() => Some(BindingAction::Disabled),
            _ => None,
        }
    }

    pub(crate) fn can_switch_application(&self) -> bool {
        self.main_awake
            && !self.pending
            && self.target != Target::Disabled
            && self.owns_pad()
            && !self.keyboard_captured()
            && self.keyboard_pending_until.is_none()
            && self.observe.is_none()
    }

    fn bind_action(&mut self, source: Source, action: BindingAction, now: Instant) {
        let output = match action {
            BindingAction::Disabled => return,
            BindingAction::Hold(button) => button,
            BindingAction::Scroll(horizontal, vertical) => {
                self.out(OutputEvent::Scroll(horizontal, vertical));
                return;
            }
            BindingAction::Chord(keys) => {
                for key in keys.into_iter().flatten() {
                    self.hold(source, Destination::Output(OutputButton::Key(key)));
                }
                return;
            }
            BindingAction::System(action) => {
                let (Source::Pad(device, _) | Source::StickDirection(device, ..)) = source else {
                    return;
                };
                if action == SystemAction::ToggleKeyboard {
                    self.toggle_keyboard(source, device, now);
                } else if matches!(
                    action,
                    SystemAction::SwitchApplication { .. } | SystemAction::RemoteInput
                ) {
                    if let Source::Pad(id, button) = source {
                        self.devices.get_mut(&id).unwrap().blocked.insert(button);
                    }
                    if self.can_switch_application() {
                        if let Some(event) = self.system_event(action) {
                            let lease = SourceLease(std::sync::Arc::downgrade(
                                &self.devices[&device].lease,
                            ));
                            self.effects.push(Effect::Shortcut { event, lease });
                        }
                    }
                } else if matches!(self.target, Target::Game { .. })
                    && self.preset.mode.game_mappings()
                {
                    if action == SystemAction::Screenshot {
                        self.mapped_screenshot(source);
                    } else if action == SystemAction::Sidebar && self.sidebar.is_some() {
                        let Some((device, control)) = source.system_control() else {
                            return;
                        };
                        let request = if self.mapped_mode() {
                            let Some(request) = self
                                .private_route
                                .request
                                .filter(|_| self.mapped_input(device))
                            else {
                                return;
                            };
                            Some(request)
                        } else {
                            None
                        };
                        if let Some(press) =
                            self.sidebar_press(SidebarSource::Mapping { device, request }, control)
                        {
                            self.event(InputEvent::SidebarGesture {
                                press,
                                fn_held: false,
                            });
                        }
                    } else if action.repeats() {
                        // Share one repeat deadline between sources holding the same action.
                        self.hold(source, Destination::System(action));
                        self.system_repeats
                            .entry(action)
                            .or_insert(now + REPEAT_DELAY);
                    } else {
                        self.emit_system(action);
                    }
                }
                return;
            }
            BindingAction::Pointer => {
                if let Source::Pad(id, button) = source {
                    if let Some(index) = button.dpad_index() {
                        if let Some(device) = self.devices.get_mut(&id) {
                            device.dpad_pointer[index] = true;
                            self.motion.discard(|source, kind| {
                                source == id && kind == RelativeSource::Dpad
                            });
                        }
                    }
                }
                return;
            }
        };
        // The analog trigger is emitted by its axis, not as a second button.
        if self.preset.mode == OutputMode::Gamepad {
            if let (Source::Pad(id, from), OutputButton::Gamepad(to)) = (source, output) {
                let trigger = match from {
                    Button::LeftTrigger => Some(Axis::LeftTrigger),
                    Button::RightTrigger => Some(Axis::RightTrigger),
                    _ => None,
                };
                if from == to
                    && trigger.is_some_and(|axis| self.devices[&id].axes[axis.index()] != 0.0)
                {
                    return;
                }
            }
        }
        self.hold(source, Destination::Output(output));
    }

    fn home_button(&mut self, id: u64, pressed: bool, now: Instant) {
        // An edge can arrive before the timeout runs. Resolve the elapsed
        // gesture before treating the edge as part of it.
        self.settle_home(now);
        if pressed {
            if let Some(press) = self.home.as_mut() {
                if press.device == id && press.phase == HomePhase::Between {
                    press.phase = HomePhase::Second;
                    press.due = now + SystemKeys::HOLD;
                } else if let Some(device) = self.devices.get_mut(&id) {
                    device.blocked.insert(Button::Home);
                }
                return;
            }
            self.home = Some(HomePress {
                device: id,
                phase: HomePhase::First,
                due: now + SystemKeys::HOLD,
            });
        } else if let Some(press) = self.home.as_mut().filter(|press| press.device == id) {
            if press.phase == HomePhase::Second {
                self.finish_home(HomeAction::PreviousTask);
            } else if !self.double {
                self.finish_home(HomeAction::ShowHome);
            } else {
                press.phase = HomePhase::Between;
                press.due = now + SystemKeys::DOUBLE;
            }
        }
    }

    fn settle_home(&mut self, now: Instant) {
        if let Some(press) = self.home.as_ref().filter(|press| press.due <= now) {
            self.finish_home(if press.phase == HomePhase::Between {
                HomeAction::ShowHome
            } else {
                HomeAction::ToggleSwitcher
            });
        }
    }

    fn finish_home(&mut self, action: HomeAction) {
        if self.home.take().is_none() {
            return;
        }
        self.event(InputEvent::Home {
            generation: self.generation,
            action,
        });
    }

    fn sample_axis(
        &mut self,
        id: u64,
        axis: Axis,
        raw: i32,
        normalized: f32,
        now: Instant,
    ) -> Option<f32> {
        let normalized = sanitize_axis(axis, normalized);
        let device = self.devices.get_mut(&id)?;
        device.axes[axis.index()] = normalized;
        device.raw_axes[axis.index()] = raw;
        if meaningful_axes(device, &self.preset) {
            self.activity(now);
        }
        if !self.main_awake {
            if let Some(device) = self.devices.get_mut(&id) {
                block_device(device, &self.preset);
            }
            if !axis.trigger() {
                return None;
            }
        }
        if self.main_awake && self.observing(id) {
            self.observe_sample(
                id,
                DeviceSample::Axis {
                    axis,
                    raw,
                    normalized,
                },
            );
        }
        Some(normalized)
    }

    fn axis(&mut self, id: u64, axis: Axis, raw: i32, normalized: f32, now: Instant) {
        let Some(normalized) = self.sample_axis(id, axis, raw, normalized, now) else {
            return;
        };
        let observed = self.observing(id);
        if axis.trigger() {
            let device = self.devices.get_mut(&id).expect("existing device");
            let button = trigger_button(axis);
            let down = sample_trigger(
                device,
                axis,
                self.preset.mode,
                normalized,
                self.preset.triggers,
                device.held.contains(button),
            );
            self.button(id, button, down, now);
        } else {
            let index = (axis.index() >= Axis::RightX.index()) as usize;
            self.update_stick(id, index, now);
        }
        if self.main_awake
            && matches!(self.target, Target::Game { .. })
            && !observed
            && self.keyboard_token.is_none()
            && self.keyboard_pending_until.is_none()
            && self.preset.mode == OutputMode::Gamepad
        {
            self.update_gamepad(id);
        }
    }

    fn update_stick(&mut self, id: u64, index: usize, now: Instant) {
        let observed = self.observing(id);
        let owner = self.source_owner(Source::Stick(id, index));
        let keyboard =
            self.keyboard_token.is_some() || owner.is_some_and(|o| o.layer == InputLayer::Keyboard);
        let overlay = owner.is_some_and(|o| o.layer != InputLayer::Foreground);
        let mapped = self.mapped_input(id) && !overlay;
        let device = self.devices.get_mut(&id).expect("existing device");
        if self.pending
            || self.target == Target::Disabled
            || owner.is_none()
            || self.keyboard_pending_until.is_some() && !overlay
        {
            let deadzone = self
                .preset
                .stick_for_layer(index, device.fn_active)
                .deadzone;
            block_stick(device, index, deadzone);
            return;
        }
        let config = if keyboard || overlay {
            StickConfig::for_mode(StickMode::Directions)
        } else {
            self.preset.stick_for_layer(
                index,
                device.fn_active && matches!(self.target, Target::Game { .. }),
            )
        };
        let (x, y) = vector(device, index);
        let magnitude = x.hypot(y);
        if device.stick_center[index].is_some_and(|center| magnitude <= center) {
            device.stick_center[index] = None;
            if mapped {
                // The sample which completed recentering is not a fresh movement.
                device.raw_axes[index * 2..index * 2 + 2].fill(0);
            }
        }
        device.stick_active[index] = stick_engaged(config, magnitude, device.stick_active[index]);
        let direction = if (if keyboard {
            index == 0
        } else {
            overlay || matches!(self.target, Target::Ui { .. })
        }) && !observed
            && device.stick_active[index]
            && device.stick_center[index].is_none()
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
        let navigation_changed = std::mem::replace(&mut device.nav[index], direction) != direction;
        let fn_layer = device.fn_active;
        let previous = device.stick_directions[index];
        let digital = if matches!(self.target, Target::Game { .. })
            && !keyboard
            && !overlay
            && (self.preset.mode == OutputMode::KeyboardMouse || mapped)
            && config.mode == StickMode::Directions
            && !observed
            && device.stick_center[index].is_none()
        {
            let y = if config.invert_y { -y } else { y };
            let values = [-y, x, y, -x];
            std::array::from_fn(|direction| {
                let value = values[direction];
                if previous[direction] {
                    value > config.deadzone
                } else {
                    value > 0.0 && value >= config.deadzone + config.hysteresis
                }
            })
        } else {
            [false; 4]
        };
        device.stick_directions[index] = digital;
        if navigation_changed {
            let source = Source::Stick(id, index);
            self.release_navigation(source, now);
            if let Some(action) = direction {
                self.navigate(source, action, now);
            }
        }
        if previous != digital {
            self.release(|source| {
                matches!(source, Source::StickDirection(device, stick, dir)
                    if device == id && stick == index && !digital[dir])
            });
            for direction in 0..4 {
                if digital[direction] && !previous[direction] {
                    let source = Source::StickDirection(id, index, direction);
                    let action = if mapped {
                        self.mapped.direction(index, direction, fn_layer)
                    } else {
                        BindingAction::from(
                            &self.preset.directions_for_layer(index, fn_layer)[direction],
                        )
                    };
                    self.bind_action(source, action, now);
                    if self.keyboard_pending_until.is_some() {
                        break;
                    }
                }
            }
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
            let config = self.preset.stick_for_layer(index, false);
            if config.mode == StickMode::Gamepad
                && self.game_axis(Axis::ALL[index * 2])
                && device.stick_active[index]
                && device.stick_center[index].is_none()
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
                && !device.trigger_center[index]
                && self.game_axis(Axis::ALL[axis])
                && *self.preset.resolved_binding(button, false)
                    == (Binding::GamepadButton { button })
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

    pub fn tick_timeouts(&mut self, now: Instant) {
        if self
            .keyboard_pending_until
            .is_some_and(|(due, _)| due <= now)
        {
            self.end_keyboard_request();
        }
        if self
            .devices
            .values()
            .any(|device| !device.held.is_empty() || meaningful_axes(device, &self.preset))
        {
            self.activity(now);
        }
        self.settle_home(now);
        if self.bottom.idle(now) {
            self.cancel_contacts(|c, _| c.screen() == Screen::Bottom);
            self.release(|source| matches!(source, Source::Bottom(_)));
            self.event(InputEvent::BottomIdle);
        }
    }

    fn continuous_game_output(&self) -> bool {
        self.main_awake
            && self.keyboard_token.is_none()
            && self.keyboard_pending_until.is_none()
            && matches!(self.target, Target::Game { .. })
            && (self.preset.mode == OutputMode::KeyboardMouse || self.mapped.active)
            && self.devices.iter().any(|(&id, device)| {
                let [up, right, down, left] = device.dpad_pointer;
                !self.observing(id)
                    && (self.preset.mode == OutputMode::KeyboardMouse || self.mapped_input(id))
                    && (up != down
                        || right != left
                        || (0..2).any(|index| {
                            self.game_axis(Axis::ALL[index * 2])
                                && device.stick_active[index]
                                && device.stick_center[index].is_none()
                                && matches!(
                                    self.preset.stick_for_layer(index, device.fn_active).mode,
                                    StickMode::Mouse | StickMode::Scroll
                                )
                        }))
            })
    }

    pub fn next_tick(&self, now: Instant) -> Duration {
        let deadlines = [
            self.quick_wake(),
            self.keyboard_pending_until.map(|(until, _)| until),
            self.home.as_ref().map(|press| press.due),
            self.repeat.map(|(_, due)| due),
            self.remote.deadline(),
            self.bottom.deadline(),
            self.keyboard_intercepting()
                .then_some(now + Duration::from_millis(50)),
            self.continuous_game_output()
                .then_some(now + Duration::from_millis(5)),
            self.idle_tracking
                .then_some(now + Duration::from_millis(200)),
        ];
        deadlines
            .into_iter()
            .flatten()
            .chain(self.keyboard_repeats.iter().flatten().map(|&(_, due)| due))
            .chain(self.system_repeats.values().copied())
            .min()
            .map_or(Duration::from_millis(750), |due| {
                due.saturating_duration_since(now)
            })
    }

    #[cfg(test)]
    pub fn tick(&mut self, now: Instant) {
        self.tick_timeouts(now);
        self.tick_game_output(now);
    }

    /// Run after receiving physical releases, including releases detected on this tick.
    pub fn tick_game_output(&mut self, now: Instant) {
        if !self.main_awake
            || self.keyboard_token.is_some()
            || self.keyboard_pending_until.is_some()
        {
            return;
        }
        if !matches!(self.target, Target::Game { .. })
            || !(self.preset.mode == OutputMode::KeyboardMouse || self.mapped.active)
        {
            return;
        }
        let mapped_request = self.private_route.request.filter(|_| self.mapped.active);
        for (&action, due) in &mut self.system_repeats {
            if now >= *due {
                self.effects
                    .push(Effect::Event(if let Some(request) = mapped_request {
                        InputEvent::MappedSystem {
                            generation: self.generation,
                            request,
                            action,
                        }
                    } else {
                        InputEvent::System {
                            generation: self.generation,
                            action,
                        }
                    }));
                *due = now + SYSTEM_REPEAT_INTERVAL;
            }
        }
        let elapsed = self
            .last_tick
            .replace(now)
            .map(|last| now.saturating_duration_since(last));
        let Some(elapsed) = elapsed else {
            return;
        };
        let seconds = elapsed.min(Duration::from_millis(30)).as_secs_f32();
        let (mut mouse, mut wheel) = (None, None);
        for (&id, device) in &self.devices {
            if self.observing(id) || self.mapped.active && !self.mapped.includes(id) {
                continue;
            }
            let [up, right, down, left] = device.dpad_pointer;
            let x = f32::from(i8::from(right) - i8::from(left));
            let y = f32::from(i8::from(down) - i8::from(up));
            if x != 0.0 || y != 0.0 {
                let speed = DPAD_POINTER_SPEED / x.hypot(y);
                RelativeInput {
                    device: id,
                    source: RelativeSource::Dpad,
                    rate: (x * speed, y * speed),
                }
                .prefer_strongest(&mut mouse);
            }
            for index in 0..2 {
                let config = self.preset.stick_for_layer(index, device.fn_active);
                if !self.game_axis(Axis::ALL[index * 2])
                    || !device.stick_active[index]
                    || device.stick_center[index].is_some()
                {
                    continue;
                }
                let strongest = match config.mode {
                    StickMode::Mouse => &mut mouse,
                    StickMode::Scroll => &mut wheel,
                    _ => continue,
                };
                let (x, y) = curved_vector(device, index, config);
                RelativeInput {
                    device: id,
                    source: RelativeSource::Stick(index),
                    rate: (x * config.speed, y * config.speed),
                }
                .prefer_strongest(strongest);
            }
        }
        if let Some(input) = mouse {
            let (dx, dy) = self.motion.integrate(input, seconds);
            if dx != 0 || dy != 0 {
                self.out(OutputEvent::Move(dx, dy));
            }
        }
        if let Some(input) = wheel {
            let (x, y) = self.scroll.integrate(input, seconds);
            let horizontal = x.clamp(-32, 32) as i8;
            let vertical = y.clamp(-32, 32) as i8;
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
    device.blocked = device.held;
    device.quick_press = None;
    device.nav = [None; 2];
    device.dpad_pointer = [false; 4];
    let fn_active = std::mem::take(&mut device.fn_active);
    for index in 0..2 {
        let before = preset.stick_for_layer(index, fn_active);
        let base = preset.stick_for_layer(index, false);
        block_stick(device, index, before.deadzone.min(base.deadzone));
        let axis = Axis::LeftTrigger.index() + index;
        device.trigger_blocked[index] = device.axes[axis] > preset.triggers.release;
        device.trigger_center[index] = trigger_needs_center(device, preset.mode, axis);
    }
}

fn trigger_needs_center(device: &Device, mode: OutputMode, axis: usize) -> bool {
    match mode {
        OutputMode::Gamepad => device.axes[axis] != 0.0,
        OutputMode::MappedXbox => device.raw_axes[axis] != 0,
        _ => false,
    }
}

fn block_stick(device: &mut Device, index: usize, deadzone: f32) {
    let center = device.stick_center[index].map_or(deadzone, |previous| previous.min(deadzone));
    let (x, y) = vector(device, index);
    device.stick_center[index] = (x.hypot(y) > center).then_some(center);
    device.stick_active[index] = false;
    device.stick_directions[index] = [false; 4];
}

fn sample_trigger(
    device: &mut Device,
    axis: Axis,
    mode: OutputMode,
    normalized: f32,
    thresholds: TriggerConfig,
    held: bool,
) -> bool {
    let trigger = usize::from(axis == Axis::RightTrigger);
    if normalized <= thresholds.release {
        device.trigger_blocked[trigger] = false;
    }
    if !trigger_needs_center(device, mode, axis.index()) {
        device.trigger_center[trigger] = false;
    }
    if held {
        normalized > thresholds.release
    } else {
        normalized >= thresholds.press
    }
}

fn trigger_button(axis: Axis) -> Button {
    if axis == Axis::LeftTrigger {
        Button::LeftTrigger
    } else {
        Button::RightTrigger
    }
}

fn stick_engaged(config: StickConfig, magnitude: f32, held: bool) -> bool {
    magnitude > config.deadzone && (held || magnitude >= config.deadzone + config.hysteresis)
}

fn vector(device: &Device, index: usize) -> (f32, f32) {
    (device.axes[index * 2], device.axes[index * 2 + 1])
}

fn meaningful_axes(device: &Device, preset: &Preset) -> bool {
    (0..2).any(|index| {
        let config = preset.stick_for_layer(index, device.fn_active);
        let (x, y) = vector(device, index);
        x.hypot(y) > config.deadzone + config.hysteresis
    }) || device.axes[Axis::LeftTrigger.index()] >= preset.triggers.press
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
        Button::Select => Navigation::Select,
        Button::Start => Navigation::Start,
        Button::RightTrigger => Navigation::RightTrigger,
        _ => return None,
    })
}
