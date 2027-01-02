use super::*;
use std::sync::Arc;

pub(super) struct Runtime {
    pub table: Option<Box<DirectionTable>>,
    pub version: u64,
    authority: Arc<()>,
    owner: Option<(u64, u64, InputOwner)>,
    next: u64,
    active: Option<Gesture>,
    pub report: Option<DirectionReport>,
    pub frame_directions: u8,
    group_pad: Option<u64>,
    pub(super) keyboard: Option<DirectionToken>,
}

struct Gesture {
    token: DirectionToken,
    pad: u64,
    entered: u8,
    candidates: u8,
    waiting: bool,
    finished: bool,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            table: None,
            version: 0,
            authority: Arc::new(()),
            owner: None,
            next: 0,
            active: None,
            report: None,
            frame_directions: 0,
            group_pad: None,
            keyboard: None,
        }
    }
}

impl Engine {
    pub(super) fn direction_report(&mut self, report: Option<DirectionReport>) {
        self.directions.group_pad = report
            .filter(|report| report.command_release && report.directions != 0)
            .and_then(|_| self.directions.active.as_ref().map(|active| active.pad));
        self.directions.report = report;
    }

    fn direction_pair(&self, keyboard: u64) -> Option<(u64, InputOwner)> {
        if self.keys.direction_button().is_none()
            || self.pending
            || self.suspended
            || !self.main_awake
            || self.target == Target::Disabled
            || self.keyboard_intercepting()
            || self.keyboard_pending_until.is_some()
            || self.observe.is_some()
            || self.preset.direction_conflict()
            || self.directions.table.is_none()
        {
            return None;
        }
        let source = self.devices.get(&keyboard)?;
        if !source.keyboard || source.controller != Controller::InputPlumber {
            return None;
        }
        let (&pad, _) = self.devices.iter().find(|(_, device)| {
            device.controller == Controller::InputPlumber && !device.keyboard
        })?;
        let owner = self.source_owner(Source::Pad(keyboard, Button::BackRight))?;
        if owner.layer != InputLayer::Foreground
            || [Button::Up, Button::Right, Button::Down, Button::Left]
                .into_iter()
                .any(|button| self.source_owner(Source::Pad(pad, button)) != Some(owner))
            || self.mapped_mode()
                && (!self.mapped_input(pad)
                    || !self.mapped.includes(keyboard)
                    || !self.private_route.forwarding())
            || matches!(self.target, Target::Game { .. })
                && !matches!(
                    self.preset.mode,
                    OutputMode::MappedXbox | OutputMode::KeyboardMouse
                )
        {
            return None;
        }
        Some((pad, owner))
    }

    pub(super) fn direction_centered(&self, pad: u64) -> bool {
        self.devices.get(&pad).is_some_and(|device| {
            [Button::Up, Button::Right, Button::Down, Button::Left]
                .into_iter()
                .all(|button| !device.held.contains(button))
        })
    }

    fn direction_progress(&mut self, visible: bool, error: bool) {
        let Some(active) = &self.directions.active else {
            return;
        };
        let event = InputEvent::DirectionProgress {
            token: active.token.clone(),
            entered: active.entered,
            candidates: active.candidates,
            visible,
            error,
        };
        // Progress is replaceable; terminals remain independent and ordered.
        self.effects.retain(|effect| !matches!(effect,
            Effect::Event(InputEvent::DirectionProgress { token, .. })
                if token.generation == active.token.generation && token.gesture == active.token.gesture
        ));
        self.event(event);
    }

    /// Preserve a same-owner chord until its physical release. A real handoff
    /// blocks only controls already down and lets the new owner use fresh input.
    pub(super) fn invalidate_directions(&mut self, keep_chord: bool) {
        self.direction_progress(false, false);
        self.directions.authority = Arc::new(());
        self.directions.owner = None;
        if self.directions.keyboard.take().is_some() {
            self.end_keyboard_request();
        }
        if let Some(active) = &mut self.directions.active {
            active.finished = true;
            for id in [active.token.device, active.pad] {
                if let Some(device) = self.devices.get_mut(&id) {
                    for button in [
                        Button::BackRight,
                        Button::Up,
                        Button::Right,
                        Button::Down,
                        Button::Left,
                    ] {
                        if device.held.contains(button) {
                            device.blocked.insert(button);
                        }
                    }
                }
            }
        }
        if !keep_chord {
            self.directions.active = None;
        }
    }

    pub(super) fn install_directions(&mut self, version: u64, table: Option<Box<DirectionTable>>) {
        if version < self.directions.version {
            return;
        }
        if version == self.directions.version {
            // A refresh is idempotent, never a way to reinterpret an index.
            return;
        }
        if let Some(error) = table.as_ref().and_then(|table| table.validate().err()) {
            self.event(InputEvent::Error {
                kind: InputErrorKind::Preset,
                message: error.into(),
            });
            return;
        }
        self.invalidate_directions(true);
        self.directions.version = version;
        self.directions.table = table;
    }

    pub(super) fn directions_route_changed(&mut self) {
        let previous = self.directions.owner.or_else(|| {
            self.directions
                .active
                .as_ref()
                .map(|active| (active.pad, active.token.device, active.token.owner))
        });
        if let Some((pad, keyboard, owner)) = previous {
            if self.source_owner(Source::Pad(keyboard, Button::BackRight)) != Some(owner)
                || [Button::Up, Button::Right, Button::Down, Button::Left]
                    .into_iter()
                    .any(|button| self.source_owner(Source::Pad(pad, button)) != Some(owner))
                || self.keyboard_intercepting()
            {
                self.invalidate_directions(false);
            }
        }
    }

    pub(crate) fn direction_current(&self, token: &DirectionToken, keyboard: bool) -> bool {
        token.current()
            && token.generation == self.generation
            && token.version == self.directions.version
            && !self.pending
            && self.main_awake
            && self.target != Target::Disabled
            && if keyboard {
                self.directions.keyboard.as_ref() == Some(token)
            } else {
                self.direction_pair(token.device)
                    .is_some_and(|(_, owner)| owner == token.owner)
            }
    }

    pub(super) fn cancel_direction_keyboard(&mut self, token: DirectionToken) {
        if self.directions.keyboard.as_ref() == Some(&token) && token.generation == self.generation
        {
            self.directions.keyboard = None;
            self.end_keyboard_request();
        }
    }

    pub(super) fn directions_in_flight(&self) -> bool {
        self.directions.active.is_some()
            || self.devices.values().any(|d| {
                [Button::Up, Button::Right, Button::Down, Button::Left]
                    .into_iter()
                    .any(|b| d.blocked.contains(b))
            })
    }

    // Called after physical/blocked bookkeeping, before Fn and mapping. Releases
    // captured before the chord still go through their original hold records.
    pub(super) fn direction_button(
        &mut self,
        id: u64,
        button: Button,
        pressed: bool,
        blocked: bool,
        now: Instant,
    ) -> bool {
        if button.reserved() && pressed {
            self.invalidate_directions(true);
            return false;
        }
        if self.directions.group_pad == Some(id) && button.dpad_index().is_some() && pressed {
            self.devices.get_mut(&id).unwrap().blocked.insert(button);
            return true;
        }
        if let Some(active) = &self.directions.active {
            let same = id == active.pad || id == active.token.device;
            if same && button == self.modifier().unwrap_or(Button::Home) && pressed {
                self.devices.get_mut(&id).unwrap().blocked.insert(button);
                return true;
            }
            if id == active.token.device && button == Button::BackRight && !pressed {
                self.direction_progress(false, false);
                self.directions.active = None;
                return true;
            }
            if id == active.pad && button.dpad_index().is_some() {
                // A prior game press owns its release even while waiting for center.
                if !pressed {
                    let had_hold = self
                        .holds
                        .iter()
                        .any(|held| held.source == Source::Pad(id, button));
                    if self.direction_centered(id) {
                        self.directions.active.as_mut().unwrap().waiting = false;
                    }
                    if had_hold {
                        self.release_navigation(Source::Pad(id, button), now);
                    }
                    return true;
                }
                if blocked {
                    return true;
                }
                self.devices.get_mut(&id).unwrap().blocked.insert(button);
                let report = self.directions.report.unwrap_or_default();
                if report.command_release || self.directions.frame_directions.count_ones() > 1 {
                    self.directions.active.as_mut().unwrap().waiting = true;
                    return true;
                }
                self.direction_step(button, now);
                return true;
            }
        }
        if button != Button::BackRight || !pressed || blocked {
            return false;
        }
        let Some((pad, owner)) = self.direction_pair(id) else {
            return false;
        };
        // The full-report pass settles a simultaneous Fn before this path.
        // Independent reports retain their physical/paired-node order.
        if self.modifier_held(id, Some(owner)) {
            self.devices.get_mut(&id).unwrap().blocked.insert(button);
            return true;
        }
        let Some(gesture) = self.directions.next.checked_add(1) else {
            return true;
        };
        self.directions.next = gesture;
        if self
            .directions
            .report
            .is_some_and(|report| report.command_release && report.directions != 0)
        {
            self.directions.group_pad = Some(pad);
        }
        self.directions.owner = Some((pad, id, owner));
        let entries = self.directions.table.as_ref().unwrap().entries.len();
        let token = DirectionToken {
            generation: self.generation,
            version: self.directions.version,
            gesture,
            device: id,
            owner,
            request: self
                .mapped_mode()
                .then_some(self.private_route.request)
                .flatten(),
            keyboard_lease: SourceLease(Arc::downgrade(&self.devices[&id].lease)),
            pad_lease: SourceLease(Arc::downgrade(&self.devices[&pad].lease)),
            authority: SourceLease(Arc::downgrade(&self.directions.authority)),
        };
        self.directions.active = Some(Gesture {
            token,
            pad,
            entered: 0,
            candidates: ((1u16 << entries) - 1) as u8,
            waiting: !self.direction_centered(pad),
            finished: entries == 0,
        });
        self.direction_progress(true, false);
        true
    }

    fn direction_step(&mut self, button: Button, now: Instant) {
        let Some(active) = &mut self.directions.active else {
            return;
        };
        if active.waiting || active.finished {
            return;
        }
        let table = self.directions.table.as_ref().unwrap();
        let mut candidates = 0;
        let mut complete = None;
        for (i, entry) in table.entries.iter().enumerate() {
            if active.candidates & (1 << i) != 0
                && entry.sequence[active.entered as usize] == button
            {
                candidates |= 1 << i;
                if entry.sequence.len() == active.entered as usize + 1 {
                    complete = Some((i as u8, entry.keyboard));
                }
            }
        }
        if candidates == 0 {
            active.entered = 0;
            active.candidates = ((1u16 << table.entries.len()) - 1) as u8;
            self.direction_progress(true, true);
            return;
        }
        active.entered += 1;
        active.candidates = candidates;
        if let Some((entry, keyboard)) = complete {
            active.finished = true;
            let token = active.token.clone();
            // Issue the terminal before hiding. Keyboard capture owns the same
            // request, and never emits a second generic ToggleKeyboard event.
            if keyboard {
                self.reset_pad_gate();
                self.directions.keyboard = Some(token.clone());
                self.keyboard_pending_until =
                    Some((now + KEYBOARD_REQUEST_TIMEOUT, Controller::InputPlumber));
            }
            self.event(InputEvent::DirectionComplete {
                token,
                entry,
                keyboard,
            });
            self.direction_progress(false, false);
        } else {
            self.direction_progress(true, false);
        }
    }
}
