//! The validated scene determines one ordinary recipient. A keyboard lease
//! can take over the pad without changing that scene or its X11 owner.
use super::*;
use wdeck_input::{
    InputLayer, InputMask, InputOwner, InputPhase, InputRoutes, InputRule, RoutedAction,
};

#[derive(Default)]
pub(crate) struct Routes {
    generation: u64,
    revision: u64,
    last_keyboard: u64,
    owner: Option<InputOwner>,
    acknowledged: bool,
}

fn scene_layer(role: Option<Role>) -> InputLayer {
    match role {
        Some(Role::Shell) => InputLayer::Sidebar,
        Some(Role::Switcher) => InputLayer::Multitask,
        _ => InputLayer::Foreground,
    }
}

impl Routes {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn publish(
        &mut self,
        generation: u64,
        role: Option<Role>,
        keyboard: Option<u64>,
    ) -> Input {
        if self.generation != generation {
            self.acknowledged = false;
            self.generation = generation;
            self.last_keyboard = 0;
        }
        self.revision = self
            .revision
            .checked_add(1)
            .expect("input revision exhausted");
        let mut rules = InputRoutes::new(self.revision);
        let scene = InputOwner {
            layer: scene_layer(role),
            instance: generation,
        };
        rules
            .set(scene, &[InputRule::receive(InputMask::ALL)])
            .expect("valid scene");
        // X11 dispatches native pointer gestures through the window's input shape.
        // A passive banner never needs a new snapshot. Reserved actions stay out
        // of the ordinary masks, even when a sidebar owns the entire surface.
        let previous = self.owner;
        self.owner = Some(scene);
        if let Some(id) = keyboard.filter(|_| scene.layer == InputLayer::Foreground) {
            let owner = InputOwner {
                layer: InputLayer::Keyboard,
                instance: id,
            };
            rules
                .set(owner, &[InputRule::receive(InputMask::GAMEPAD)])
                .expect("valid keyboard");
            self.last_keyboard = id;
            self.owner = Some(owner);
        } else if self.last_keyboard != 0 {
            rules
                .disable(InputOwner {
                    layer: InputLayer::Keyboard,
                    instance: self.last_keyboard,
                })
                .expect("retire keyboard");
        }
        // The same foreground can be restored inside one focus generation.
        // Its old press may still be queued. The worker sends RoutesReady in
        // order, after cancelling the old sources and before the new presses.
        self.acknowledged &= previous == self.owner;
        Input::SetRoutes {
            generation,
            routes: Box::new(rules),
        }
    }

    fn acknowledge(&mut self, generation: u64, revision: u64) -> Option<u64> {
        if self.generation != generation || self.revision != revision {
            return None;
        }
        self.acknowledged = true;
        self.owner
            .filter(|o| o.layer == InputLayer::Keyboard)
            .map(|o| o.instance)
    }

    fn accepts(&self, generation: u64, owner: InputOwner) -> bool {
        self.acknowledged && generation == self.generation && self.owner == Some(owner)
    }
}

impl Core {
    pub(crate) fn refresh_pad_routes(&mut self, keyboard: Option<u64>) -> Result<()> {
        if self.focus.epoch == 0 {
            return Ok(());
        }
        let Some(owner) = self.focus.active() else {
            return Ok(());
        };
        let command = self
            .monitor
            .pad_routes
            .publish(self.focus.epoch, owner.role, keyboard);
        self.send_input(command)
    }

    pub(super) fn apply_route_receipt(&mut self, generation: u64, revision: u64) -> Result<()> {
        if let Some(token) = self.monitor.pad_routes.acknowledge(generation, revision) {
            self.keyboard_ready(generation, token)?;
        }
        Ok(())
    }

    fn navigate_current(&mut self, generation: u64, action: Navigation) -> Result<()> {
        let Some(role) = self.focus.active().and_then(|owner| owner.role) else {
            return Ok(());
        };
        if self.monitor.motion.closing(generation) {
            if action == Navigation::Back {
                self.reverse_exit(role)?;
            }
            return Ok(());
        }
        if action == Navigation::Back && role == Role::Home && self.waiting_launch().is_some() {
            self.dismiss_launch_card();
            return Ok(());
        }
        let nav = match action {
            Navigation::Select if role == Role::Files => Nav::Close,
            Navigation::Select if matches!(role, Role::Import | Role::Home) => Nav::Select,
            Navigation::Select | Navigation::RightTrigger => return Ok(()),
            _ => navigation(action),
        };
        self.trace("nav");
        self.emit_page(role, Event::Navigate(nav));
        Ok(())
    }

    pub(super) fn route_navigation(
        &mut self,
        generation: u64,
        owner: InputOwner,
        action: RoutedAction,
        phase: InputPhase,
    ) -> Result<()> {
        let RoutedAction::Navigation(action) = action else {
            return Ok(());
        };
        if generation != self.focus.epoch
            || !self.focus.confirmed
            || !self.monitor.pad_routes.accepts(generation, owner)
            || self.control.idle.input_blocked()
        {
            return Ok(());
        }
        let down = matches!(phase, InputPhase::Press | InputPhase::Repeat);
        if owner.layer == InputLayer::Keyboard {
            if phase == InputPhase::Cancel {
                self.cancel_keyboard_press(owner.instance);
            } else {
                self.keyboard_pad(generation, owner.instance, navigation(action), down)?;
            }
        } else if down {
            self.navigate_current(generation, action)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_input::Screen;

    #[test]
    fn worker_cancels_a_held_pad_before_keyboard_handoff_and_requires_a_fresh_press() {
        use wdeck_input::{spawn_simulated, Button, DeviceInfo, PhysicalEvent};
        let (worker, device, _output) = spawn_simulated().unwrap();
        let send = |c| worker.send(c).unwrap();
        let read = || worker.events.recv_timeout(Duration::from_secs(2)).unwrap();
        let press = |pressed| {
            device
                .send(PhysicalEvent::Button {
                    device: 1,
                    button: Button::South,
                    pressed,
                })
                .unwrap()
        };
        let mut routes = Routes::default();
        let generation = 12;
        send(Input::BeginFocus {
            generation,
            seat_sequence: None,
        });
        assert_eq!(read(), InputEvent::Stopped { generation });
        send(routes.publish(generation, Some(Role::Home), None));
        send(Input::ConfirmFocus {
            generation,
            seat_sequence: None,
            target: ReceiverTarget::Ui { window: 7 },
            preset: Preset::desktop(),
            keyboard_capture: None,
        });
        assert_eq!(
            read(),
            InputEvent::RoutesReady {
                generation,
                revision: 1
            }
        );
        assert_eq!(read(), InputEvent::FocusReady { generation });
        device
            .send(PhysicalEvent::Connect {
                info: DeviceInfo {
                    id: 1,
                    name: "pad".into(),
                    path: "test".into(),
                    buttons: vec![Button::South],
                    axes: vec![],
                },
                held: vec![],
                axes: [0.; 6],
            })
            .unwrap();
        assert!(matches!(read(), InputEvent::DeviceAdded(_)));
        let expect = |layer, instance, phase| InputEvent::Routed {
            generation,
            owner: InputOwner { layer, instance },
            action: RoutedAction::Navigation(Navigation::Confirm),
            phase,
        };
        press(true);
        assert_eq!(
            read(),
            expect(InputLayer::Foreground, generation, InputPhase::Press)
        );
        send(routes.publish(generation, Some(Role::Home), Some(19)));
        assert_eq!(
            read(),
            expect(InputLayer::Foreground, generation, InputPhase::Cancel)
        );
        assert_eq!(
            read(),
            InputEvent::RoutesReady {
                generation,
                revision: 2
            }
        );
        press(false);
        press(true);
        assert_eq!(read(), expect(InputLayer::Keyboard, 19, InputPhase::Press));
        send(routes.publish(generation, Some(Role::Home), None));
        assert_eq!(read(), expect(InputLayer::Keyboard, 19, InputPhase::Cancel));
        assert_eq!(
            read(),
            InputEvent::RoutesReady {
                generation,
                revision: 3
            }
        );
        press(false);
        press(true);
        press(false);
        assert_eq!(
            read(),
            expect(InputLayer::Foreground, generation, InputPhase::Press)
        );
        assert_eq!(
            read(),
            expect(InputLayer::Foreground, generation, InputPhase::Release)
        );
        send(Input::Shutdown);
        worker.thread.join().unwrap();
    }

    fn table(command: Input) -> Box<InputRoutes> {
        let Input::SetRoutes { routes, .. } = command else {
            panic!("missing routes")
        };
        routes
    }

    #[test]
    fn a_background_press_still_in_the_mailbox_cannot_survive_a_round_trip() {
        let mut routes = Routes::default();
        let app = InputOwner {
            layer: InputLayer::Foreground,
            instance: 7,
        };
        routes.publish(7, Some(Role::Home), None);
        routes.acknowledge(7, 1);
        assert!(routes.accepts(7, app));
        routes.publish(7, Some(Role::Home), Some(12));
        routes.publish(7, Some(Role::Home), None);
        // The worker has not yet acknowledged that the pad is back at Home.
        assert!(!routes.accepts(7, app));
        routes.acknowledge(7, 1);
        routes.acknowledge(7, 2);
        assert!(!routes.accepts(7, app));
        routes.acknowledge(7, 3);
        assert!(routes.accepts(7, app));
    }

    #[test]
    fn pad_lease_is_narrow_and_old_ack_cannot_rearm_it() {
        let mut routes = Routes::default();
        let app = InputOwner {
            layer: InputLayer::Foreground,
            instance: 7,
        };
        let keyboard = InputOwner {
            layer: InputLayer::Keyboard,
            instance: 12,
        };
        let normal = table(routes.publish(7, Some(Role::Home), None));
        assert_eq!(
            normal.resolve(InputMask::DPAD, Screen::Main, None),
            Some(app)
        );
        let osk = table(routes.publish(7, Some(Role::Home), Some(12)));
        assert_eq!(
            osk.resolve(InputMask::DPAD, Screen::Main, None),
            Some(keyboard)
        );
        assert_eq!(
            osk.resolve(InputMask::TOUCH, Screen::Main, Some((1, 2))),
            Some(app)
        );
        assert_eq!(
            osk.resolve(InputMask::TOUCH, Screen::Bottom, None),
            Some(app)
        );
        assert!(!routes.accepts(7, app));
        assert_eq!(routes.acknowledge(7, osk.revision), Some(12));
        assert!(routes.accepts(7, keyboard));
        routes.publish(7, Some(Role::Home), None);
        routes.publish(7, Some(Role::Home), Some(13));
        assert_eq!(routes.acknowledge(7, osk.revision), None);
        assert!(!routes.accepts(7, keyboard));
        assert!(!routes.accepts(6, routes.owner.unwrap()));
    }

    #[test]
    fn sidebar_owns_nested_and_standalone_input_and_cannot_pass_it_to_keyboard() {
        let mut routes = Routes::default();
        for (generation, role, layer) in [
            (5, None, InputLayer::Foreground),
            (6, Some(Role::Switcher), InputLayer::Multitask),
            (7, Some(Role::Shell), InputLayer::Sidebar),
        ] {
            let snapshot = table(routes.publish(generation, role, role.map(|_| 33)));
            for (mask, screen) in [
                (InputMask::ABXY, Screen::Main),
                (InputMask::TOUCH, Screen::Bottom),
            ] {
                assert_eq!(
                    snapshot.resolve(mask, screen, None),
                    Some(InputOwner {
                        layer,
                        instance: generation
                    })
                );
            }
        }
    }
}
