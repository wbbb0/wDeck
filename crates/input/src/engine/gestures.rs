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

impl Engine {
    pub(crate) fn sidebar_current(&self, press: &mut SidebarPress) -> bool {
        let id = match press.source {
            SidebarSource::QuickAccess { device } => device,
            SidebarSource::Mapping { device, request } => {
                if self.keyboard_pending_until.is_some()
                    || self.keyboard_intercepting()
                    || request.is_some_and(|r| {
                        self.private_route.request != Some(r) || !self.mapped_input(device)
                    })
                {
                    return false;
                }
                device
            }
            SidebarSource::XShortcut { .. } => return false,
        };
        let Some(node) = self.devices.get(&id) else {
            return false;
        };
        press
            .lease
            .get_or_insert_with(|| SourceLease(Arc::downgrade(&node.lease)));
        press.generation == self.generation
            && press.current()
            && self.main_awake
            && !self.pending
            && (self.suspended || self.target != Target::Disabled)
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
            let short = self.sidebar_press(SidebarSource::QuickAccess { device: id });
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
                ScreenshotControl::Button(Button::QuickAccess),
                ScreenshotSource::Chassis,
                hold.at,
            );
        }
    }

    // Called only after the gate, observation and source-owner checks. UI
    // takeover never inherits a game's optional Extra override.
    pub(super) fn chassis_extra(
        &mut self,
        id: u64,
        owner: Option<InputOwner>,
        layer: bool,
    ) -> bool {
        if !self.chassis(id) {
            return false;
        }
        let game = matches!(self.target, Target::Game { .. })
            && self.keyboard_token.is_none()
            && owner.is_some_and(|owner| owner.layer == InputLayer::Foreground);
        if self
            .keys
            .default_action(Button::Extra, game.then_some((&self.preset, layer)))
            .is_none()
        {
            return false;
        }
        if self.keyboard_pending_until.is_none()
            && (!game
                || !self.preset.mode.private_gamepad()
                || self.private_route.forwarding() && self.mapped.includes(id))
        {
            if let Some(at) = self.source_time {
                self.screenshot(
                    id,
                    ScreenshotControl::Button(Button::Extra),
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
        let (id, control) = match source {
            Source::Pad(id, button) => (id, ScreenshotControl::Button(button)),
            Source::StickDirection(id, stick, dir) => (
                id,
                ScreenshotControl::Stick {
                    side: StickSide::from_right(stick == 1),
                    direction: [
                        Navigation::Up,
                        Navigation::Right,
                        Navigation::Down,
                        Navigation::Left,
                    ][dir],
                },
            ),
            _ => return,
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
        control: ScreenshotControl,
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
        if press.source == ScreenshotSource::Chassis {
            return self.chassis(press.device);
        }
        matches!(self.target, Target::Game { .. })
            && !self.keyboard_intercepting()
            && self.keyboard_pending_until.is_none()
            && match press.source {
                ScreenshotSource::Layout => self.preset.mode == OutputMode::KeyboardMouse,
                ScreenshotSource::Mapped { request } => {
                    self.private_route.request == Some(request) && self.mapped_input(press.device)
                }
                ScreenshotSource::Chassis => unreachable!(),
            }
    }
}
