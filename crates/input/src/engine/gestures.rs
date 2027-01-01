use super::*;
use std::sync::Arc;

pub(super) struct QuickPress {
    short: Option<SidebarPress>,
    held: Option<Hold>,
}

struct Hold {
    at: Instant,
    stamp: Duration,
    wake: Option<Instant>,
    observing: bool,
}

impl Source {
    pub(super) fn system_control(self) -> Option<(u64, SystemControl)> {
        match self {
            Source::Pad(id, button) => Some((id, SystemControl::Button(button))),
            Source::StickDirection(id, stick, dir) => Some((
                id,
                SystemControl::Stick {
                    side: StickSide::from_right(stick == 1),
                    direction: [
                        Navigation::Up,
                        Navigation::Right,
                        Navigation::Down,
                        Navigation::Left,
                    ][dir],
                },
            )),
            _ => None,
        }
    }
}

impl Engine {
    pub(super) fn sidebar_press(
        &self,
        source: SidebarSource,
        control: SystemControl,
    ) -> Option<SidebarPress> {
        let device = match source {
            SidebarSource::QuickAccess { device } | SidebarSource::Mapping { device, .. } => device,
            SidebarSource::XShortcut { .. } => return None,
        };
        let mut press =
            self.sidebar
                .as_ref()?
                .capture(self.generation, 0, source, self.source_time);
        press.lease = Some(SourceLease(Arc::downgrade(
            &self.devices.get(&device)?.lease,
        )));
        press.control = Some(control);
        Some(press)
    }

    fn mapping_current(&self, device: u64, control: SystemControl, request: Option<u64>) -> bool {
        let source = match control {
            SystemControl::Button(button) => Source::Pad(device, button),
            SystemControl::Stick { side, .. } => Source::Stick(device, side.index()),
        };
        matches!(self.target, Target::Game { .. })
            && !self.keyboard_captured()
            && self.keyboard_pending_until.is_none()
            && self
                .source_owner(source)
                .is_some_and(|owner| owner.layer == InputLayer::Foreground)
            && match request {
                None => self.preset.mode == OutputMode::KeyboardMouse,
                Some(request) => {
                    self.private_route.request == Some(request) && self.mapped_input(device)
                }
            }
    }

    pub(crate) fn sidebar_current(&self, press: &SidebarPress) -> bool {
        press.generation == self.generation
            && press.lease.as_ref().is_some_and(SourceLease::current)
            && self.main_awake
            && !self.pending
            && (self.suspended || self.target != Target::Disabled)
            && match press.source {
                SidebarSource::QuickAccess { .. } => true,
                SidebarSource::Mapping { device, request } => press
                    .control
                    .is_some_and(|control| self.mapping_current(device, control, request)),
                SidebarSource::XShortcut { .. } => false,
            }
    }

    fn chassis(&self, id: u64) -> bool {
        self.devices.get(&id).is_some_and(|node| node.keyboard)
            && self
                .devices
                .values()
                .any(|peer| peer.controller == Controller::InputPlumber && !peer.keyboard)
    }

    pub(super) fn long_quick(&self, id: u64) -> bool {
        self.keys.quick_hold() && self.chassis(id)
    }

    pub(super) fn quick_button(&mut self, id: u64, pressed: bool) {
        if pressed {
            let held = if self.long_quick(id) {
                let (Some(at), Some(stamp)) = (self.source_time, self.quick_stamp) else {
                    return;
                };
                Some(Hold {
                    at,
                    stamp,
                    wake: Some(at + SystemKeys::HOLD + DEVICE_PRESS_WINDOW),
                    observing: self.observing(id),
                })
            } else {
                None
            };
            let short = self.sidebar_press(
                SidebarSource::QuickAccess { device: id },
                SystemControl::Button(Button::QuickAccess),
            );
            self.devices.get_mut(&id).unwrap().quick_press = Some(QuickPress { short, held });
            return;
        }
        let Some(press) = self.devices.get_mut(&id).unwrap().quick_press.take() else {
            return;
        };
        if let Some(hold) = press.held {
            let Some(elapsed) = self
                .quick_stamp
                .and_then(|stamp| stamp.checked_sub(hold.stamp))
                .filter(|_| self.source_time.is_some())
            else {
                return;
            };
            if elapsed >= SystemKeys::HOLD {
                self.finish_hold(id, hold);
                return;
            }
        }
        let fn_held = self.can_route_gamepad() && self.private_fn_held();
        if let Some(press) = press.short {
            self.event(InputEvent::SidebarGesture { press, fn_held });
        } else if self.sidebar.is_none() {
            self.event(InputEvent::QuickAccess {
                generation: self.generation,
                fn_held,
            });
        }
    }

    pub(super) fn quick_wake(&self) -> Option<Instant> {
        if !self.keys.quick_hold() {
            return None;
        }
        self.devices
            .values()
            .find_map(|d| d.quick_press.as_ref()?.held.as_ref()?.wake)
    }

    pub(crate) fn settle_quick(&mut self, id: u64, before: Duration, now: Instant) {
        let Some(press) = self.devices.get_mut(&id).map(|d| &mut d.quick_press) else {
            return;
        };
        let Some(hold) = press.as_mut().and_then(|p| p.held.as_mut()) else {
            return;
        };
        if before < hold.stamp + SystemKeys::HOLD {
            // A partial frame or backlog is now responsible for the next
            // wakeup. Never spin on a deadline that the read did not cover.
            if hold.wake.is_some_and(|due| due <= now) {
                hold.wake = None;
            }
            return;
        }
        let hold = press.take().unwrap().held.unwrap();
        self.finish_hold(id, hold);
    }

    fn finish_hold(&mut self, id: u64, hold: Hold) {
        if !hold.observing && !self.observing(id) && self.long_quick(id) {
            self.screenshot(
                id,
                SystemControl::Button(Button::QuickAccess),
                ScreenshotSource::Chassis,
                hold.at,
            );
        }
    }

    fn extra_in_game(&self, owner: InputOwner) -> bool {
        matches!(self.target, Target::Game { .. })
            && !self.keyboard_captured()
            && owner.layer == InputLayer::Foreground
    }

    fn extra_allowed(&self, id: u64, owner: Option<InputOwner>) -> bool {
        owner.is_some_and(|owner| {
            !self.extra_in_game(owner)
                || !self.preset.mode.private_gamepad()
                || self.private_route.forwarding() && self.mapped.includes(id)
        })
    }

    // Pocket DS uses Extra for screenshots outside the game. A configured
    // keyboard-close chord must still work when Extra is either half of it.
    pub(super) fn chassis_owns_extra(
        &self,
        id: u64,
        owner: Option<InputOwner>,
        layer: bool,
    ) -> bool {
        let game = owner.is_some_and(|owner| self.extra_in_game(owner));
        if !self.chassis(id)
            || self
                .keys
                .default_action(Button::Extra, game.then_some((&self.preset, layer)))
                .is_none()
        {
            return false;
        }
        if game {
            return true;
        }
        if self.modifier() == Some(Button::Extra)
            && (owner.is_some_and(|o| o.layer == InputLayer::Keyboard) || self.keyboard_captured())
        {
            return !self.preset.fn_bindings.values().any(|binding| {
                matches!(
                    binding,
                    Binding::System {
                        action: SystemAction::ToggleKeyboard
                    }
                )
            });
        }
        owner.is_none_or(|owner| self.ui_shortcut(id, Button::Extra, layer, owner).is_none())
    }

    // Called only after the gate, observation and source-owner checks.
    pub(super) fn chassis_extra(
        &mut self,
        id: u64,
        owner: Option<InputOwner>,
        layer: bool,
    ) -> bool {
        if !self.chassis_owns_extra(id, owner, layer) {
            return false;
        }
        if self.keyboard_pending_until.is_none() && self.extra_allowed(id, owner) {
            if let Some(at) = self.source_time {
                self.screenshot(
                    id,
                    SystemControl::Button(Button::Extra),
                    ScreenshotSource::Chassis,
                    at,
                );
            }
        }
        true
    }

    pub(super) fn mapped_screenshot(&mut self, source: Source) {
        let Some(at) = self.source_time else {
            return;
        };
        let Some((id, control)) = source.system_control() else {
            return;
        };
        let origin = if self.mapped_mode() {
            let Some(request) = self.private_route.request.filter(|_| self.mapped_input(id)) else {
                return;
            };
            ScreenshotSource::Mapped { request }
        } else {
            ScreenshotSource::Layout
        };
        self.screenshot(id, control, origin, at);
    }

    fn screenshot(
        &mut self,
        device: u64,
        control: SystemControl,
        source: ScreenshotSource,
        pressed_at: Instant,
    ) {
        if self.pending || self.target == Target::Disabled && !self.suspended || !self.main_awake {
            return;
        }
        self.event(InputEvent::Screenshot(ScreenshotPress {
            generation: self.generation,
            gesture: 0,
            device,
            control,
            source,
            pressed_at,
            lease: SourceLease(Arc::downgrade(&self.devices[&device].lease)),
        }));
    }

    pub(crate) fn screenshot_current(&self, press: &ScreenshotPress) -> bool {
        if press.generation != self.generation
            || !press.current()
            || self.pending
            || !self.main_awake
            || self.target == Target::Disabled && !self.suspended
            || self.observing(press.device)
        {
            return false;
        }
        match press.source {
            ScreenshotSource::Layout => self.mapping_current(press.device, press.control, None),
            ScreenshotSource::Mapped { request } => {
                self.mapping_current(press.device, press.control, Some(request))
            }
            ScreenshotSource::Chassis => {
                // A queued chassis edge survives a keyboard handoff, including
                // a toggle in this report. It cannot borrow a retired gamepad.
                self.chassis(press.device)
                    && match press.control {
                        SystemControl::Button(Button::QuickAccess) => self.keys.quick_hold(),
                        SystemControl::Button(Button::Extra) => {
                            self.keys == SystemKeys::PocketDs
                                && (self.keyboard_pending_until.is_some()
                                    || self.extra_allowed(
                                        press.device,
                                        self.source_owner(Source::Pad(press.device, Button::Extra)),
                                    ))
                        }
                        _ => false,
                    }
            }
        }
    }
}
