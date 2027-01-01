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
    // Engine holds coalesce sources with the same owner and action. A bit
    // records that the corresponding Press also reached a live UI target.
    delivered: u16,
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
        if !self.acknowledged {
            self.delivered = 0;
        }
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

    // While verifying focus there is no active() yet. Reaffirm the existing
    // foreground without deriving a new target or disturbing a newer capture.
    fn reject_keyboard(&mut self, generation: u64) -> Option<Input> {
        if self.generation != generation || self.owner?.layer != InputLayer::Foreground {
            return None;
        }
        Some(self.publish(generation, None, None))
    }

    fn admit(
        &mut self,
        generation: u64,
        owner: InputOwner,
        action: Navigation,
        phase: InputPhase,
        ready: bool,
    ) -> bool {
        if !self.accepts(generation, owner) {
            return false;
        }
        let bit = 1_u16 << action as u8;
        let held = self.delivered & bit != 0;
        match phase {
            InputPhase::Press if ready => {
                self.delivered |= bit;
                !held
            }
            InputPhase::Repeat if ready => held,
            InputPhase::Move => false,
            _ => {
                self.delivered &= !bit;
                ready && held
            }
        }
    }

    pub(super) fn accepts(&self, generation: u64, owner: InputOwner) -> bool {
        self.acknowledged && generation == self.generation && self.owner == Some(owner)
    }
}

impl Core {
    pub(super) fn keyboard_request(&mut self, generation: u64, allowed: bool) -> Result<()> {
        if generation != self.focus.epoch {
            return Ok(());
        }
        if allowed && self.shortcut_page(generation, true).is_some() {
            self.cancel_shortcut_launch();
            return self.toggle_keyboard();
        }
        self.reject_keyboard_request()
    }

    pub(crate) fn reject_keyboard_request(&mut self) -> Result<()> {
        if let Some(command) = self.monitor.pad_routes.reject_keyboard(self.focus.epoch) {
            self.send_input(command)?;
        }
        Ok(())
    }

    pub(crate) fn refresh_pad_routes(&mut self, keyboard: Option<u64>) -> Result<()> {
        if keyboard.is_some() {
            self.cancel_shortcut_launch();
        }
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
            Navigation::Select if role == crate::pages::DOWNLOADS => Nav::Select,
            Navigation::Select if matches!(role, Role::Import | Role::Home | Role::Switcher) => {
                Nav::Select
            }
            Navigation::RightTrigger if role != Role::Home => return Ok(()),
            Navigation::Select => return Ok(()),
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
        pressed_at: Option<Instant>,
        interactive: bool,
    ) -> Result<()> {
        let RoutedAction::Navigation(action) = action else {
            return Ok(());
        };
        if action == Navigation::Start
            && (owner.layer != InputLayer::Foreground
                || !self
                    .focus
                    .active()
                    .is_some_and(|t| t.role == Some(crate::pages::DOWNLOADS)))
        {
            return Ok(());
        }
        let keyboard = owner.layer == InputLayer::Keyboard;
        let target = if keyboard {
            self.keyboard_pad_target(generation, owner.instance)
        } else {
            None
        };
        let ready = interactive
            && generation == self.focus.epoch
            && self.focus.confirmed
            && !self.control.idle.input_blocked()
            && if keyboard {
                target.is_some()
            } else {
                !self.monitor.motion.closing(generation) || action == Navigation::Back
            };
        if !self
            .monitor
            .pad_routes
            .admit(generation, owner, action, phase, ready)
        {
            return Ok(());
        }
        let pressed = matches!(phase, InputPhase::Press | InputPhase::Repeat);
        if let Some((role, token)) = target {
            let event = if phase == InputPhase::Cancel {
                Event::KeyboardReset { token }
            } else {
                Event::KeyboardPad {
                    token,
                    nav: navigation(action),
                    pressed,
                }
            };
            self.emit_page(role, event);
        } else if owner.layer == InputLayer::Sidebar
            && matches!(action, Navigation::Options | Navigation::Menu)
            && self
                .focus
                .active()
                .is_some_and(|target| target.role == Some(Role::Shell))
            && self.pages.view(Role::Shell) == Some(crate::pages::View::Shelf(ShelfTab::Notices))
        {
            // Forwarding X/Y would let the UI rebind a queued press to a new
            // paint. Consume repeats and untimed edges here for both actions.
            if let (InputPhase::Press, Some(at)) = (phase, pressed_at) {
                self.trace("nav");
                if action == Navigation::Menu {
                    self.clear_notice_snapshot(notices::Clear::Pad(at), "")?;
                } else if let Some((revision, key)) = self.notices.dismiss_target(generation, at) {
                    self.field(Role::Shell, revision, "notices.dismiss", key)?;
                }
            }
        } else if pressed && (action != Navigation::RightTrigger || phase == InputPhase::Press) {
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
            pressed_at: None,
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
    #[ignore = "requires isolated 1280x720 X11 and built Home"]
    fn frame_actor_trigger_reaches_home_once_per_press_and_skips_favorites() -> Result<()> {
        use wdeck_input::{spawn_simulated, Button, DeviceInfo, PhysicalEvent};
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, signals) = crossbeam_channel::unbounded();
        let (updates, requests) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
        core.theme.reduced = true;
        crate::frame::frame_pump(signals, requests.clone())(&mut core, false)?;
        let generation = core.focus.epoch;
        let (worker, device, _output) = spawn_simulated()?;
        let read = || worker.events.recv_timeout(Duration::from_secs(3)).unwrap();
        worker
            .send(Input::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        assert_eq!(read(), InputEvent::Stopped { generation });
        worker
            .send(
                core.monitor
                    .pad_routes
                    .publish(generation, Some(Role::Home), None),
            )
            .unwrap();
        worker
            .send(Input::ConfirmFocus {
                generation,
                seat_sequence: None,
                target: ReceiverTarget::Ui {
                    window: core.window_for(Role::Home).unwrap(),
                },
                preset: Preset::desktop(),
                keyboard_capture: None,
            })
            .unwrap();
        core.input(read())?;
        assert_eq!(read(), InputEvent::FocusReady { generation });
        device
            .send(PhysicalEvent::Connect {
                info: DeviceInfo {
                    id: 1,
                    name: "pad".into(),
                    path: "test".into(),
                    buttons: vec![Button::RightTrigger],
                    axes: vec![],
                },
                held: vec![],
                axes: [0.; 6],
            })
            .unwrap();
        assert!(matches!(read(), InputEvent::DeviceAdded(_)));
        core.emit_page(Role::Home, Event::HomeTab(HomeTab::Library));
        core.emit_page(
            Role::Home,
            Event::Library {
                games: (0..200)
                    .map(|i| Game {
                        id: i.to_string(),
                        name: format!("game {i:03}"),
                        favorite: true,
                        available: true,
                        last_played: 200 - i,
                        ..Default::default()
                    })
                    .collect(),
                icons: Default::default(),
                apps: vec![],
                blurred_apps: vec![],
            },
        );
        for _ in 0..6 {
            core.emit_page(Role::Home, Event::Navigate(Nav::Right));
        }
        for expected in ["3", "17", "0"] {
            if expected == "0" {
                core.emit_page(Role::Home, Event::HomeTab(HomeTab::Favorites));
            }
            for pressed in [true, false] {
                device
                    .send(PhysicalEvent::Button {
                        device: 1,
                        button: Button::RightTrigger,
                        pressed,
                    })
                    .unwrap();
                let event = read();
                let InputEvent::Routed { owner, action, .. } = event else {
                    panic!("{event:?}")
                };
                core.input(event)?;
                if pressed {
                    core.input(InputEvent::Routed {
                        generation,
                        owner,
                        action,
                        phase: InputPhase::Repeat,
                        pressed_at: None,
                    })?;
                }
            }
            // Intercept Home's selected ID without starting a game.
            core.emit_page(Role::Home, Event::Navigate(Nav::A));
            loop {
                let update = requests.recv_timeout(Duration::from_secs(3))?;
                if let clients::Update::Request(Role::Home, _, request) = update {
                    if let Command::Game { id, .. } = request.command {
                        assert_eq!(id, expected);
                        break;
                    }
                }
            }
        }
        worker.send(Input::Shutdown).unwrap();
        worker.thread.join().unwrap();
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated X11 and built Home"]
    fn session_drops_a_direction_held_across_verify_and_answers_a_denied_shortcut() -> Result<()> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(
            crate::pages::fixture_paths(temp.path())?,
            false,
            tx,
            updates,
        )?;
        core.waiting = None;
        core.focus.epoch = 7;
        core.focus.phase = Phase::Verify;
        core.focus.target = Some(Scene {
            base: focus::Target::ui(Role::Home, 1, "home".into()),
            layer: None,
        });
        core.focus.confirmed = false;
        core.monitor.pad_routes.publish(7, Some(Role::Home), None);
        core.input(InputEvent::RoutesReady {
            generation: 7,
            revision: 1,
        })?;
        let edge = |phase| InputEvent::Routed {
            generation: 7,
            owner: InputOwner {
                layer: InputLayer::Foreground,
                instance: 7,
            },
            action: RoutedAction::Navigation(Navigation::Down),
            pressed_at: None,
            phase,
        };
        core.input(edge(InputPhase::Press))?;
        assert_eq!(core.monitor.pad_routes.delivered, 0);
        let request = |generation| InputEvent::System {
            generation,
            action: wdeck_input::SystemAction::ToggleKeyboard,
        };
        core.input(request(6))?;
        assert_eq!(core.monitor.pad_routes.revision(), 1);
        core.input(request(7))?;
        assert_eq!(core.monitor.pad_routes.revision(), 2);
        core.input(InputEvent::RoutesReady {
            generation: 7,
            revision: 2,
        })?;
        core.focus.current = core.focus.target.take();
        core.focus.confirmed = true;
        core.focus.phase = Phase::Idle;
        core.input(edge(InputPhase::Repeat))?;
        core.input(edge(InputPhase::Release))?;
        assert_eq!(core.monitor.pad_routes.delivered, 0);
        core.input(edge(InputPhase::Press))?;
        assert_ne!(core.monitor.pad_routes.delivered, 0);
        core.input(edge(InputPhase::Release))?;
        assert_eq!(core.monitor.pad_routes.delivered, 0);
        Ok(())
    }

    #[test]
    fn navigation_continuations_need_a_delivered_press_even_after_focus_or_keyboard_is_ready() {
        for (keyboard, action) in [
            (None, Navigation::Right),
            (Some(21), Navigation::Options),
            (Some(21), Navigation::PreviousTab),
            (Some(21), Navigation::Left),
        ] {
            let mut routes = Routes::default();
            routes.publish(7, Some(Role::Home), keyboard);
            let owner = routes.owner.unwrap();
            // A press before RoutesReady must not be resurrected by the receipt.
            assert!(!routes.admit(7, owner, action, InputPhase::Press, true));
            routes.acknowledge(7, 1);
            assert!(!routes.admit(7, owner, action, InputPhase::Repeat, true));
            assert!(!routes.admit(7, owner, action, InputPhase::Release, true));
            // After RoutesReady the compositor or the cold keyboard can still be pending.
            assert!(!routes.admit(7, owner, action, InputPhase::Press, false));
            assert!(!routes.admit(7, owner, action, InputPhase::Repeat, true));
            assert!(!routes.admit(7, owner, action, InputPhase::Release, true));
            assert!(routes.admit(7, owner, action, InputPhase::Press, true));
            routes.publish(7, Some(Role::Home), keyboard);
            assert!(routes.admit(7, owner, action, InputPhase::Repeat, true));
            assert!(!routes.admit(6, owner, action, InputPhase::Cancel, true));
            assert!(routes.admit(7, owner, action, InputPhase::Cancel, true));
            assert!(!routes.admit(7, owner, action, InputPhase::Repeat, true));
            assert!(routes.admit(7, owner, action, InputPhase::Press, true));
            // A cancellation during an inactive frame must still retire the press.
            assert!(!routes.admit(7, owner, action, InputPhase::Cancel, false));
            assert!(!routes.admit(7, owner, action, InputPhase::Repeat, true));
            assert!(routes.admit(7, owner, action, InputPhase::Press, true));
            routes.publish(7, Some(Role::Home), Some(22));
            routes.acknowledge(7, 3);
            let replacement = routes.owner.unwrap();
            assert!(!routes.admit(7, replacement, action, InputPhase::Repeat, true));
            assert!(routes.admit(7, replacement, action, InputPhase::Press, true));
            assert!(!routes.admit(7, owner, action, InputPhase::Release, true));
            assert!(routes.admit(7, replacement, action, InputPhase::Release, true));
        }
    }

    #[test]
    fn rejecting_a_shortcut_before_verification_renews_only_its_foreground() {
        let mut routes = Routes::default();
        let first = table(routes.publish(7, Some(Role::Home), None));
        routes.acknowledge(7, 1);
        assert!(routes.reject_keyboard(6).is_none());
        let renewed = table(routes.reject_keyboard(7).unwrap());
        assert_eq!(renewed.revision, 2);
        assert_eq!(
            renewed.resolve(InputMask::DPAD, Screen::Main, None),
            first.resolve(InputMask::DPAD, Screen::Main, None)
        );
        routes.publish(7, Some(Role::Home), Some(18));
        assert!(routes.reject_keyboard(7).is_none());
        assert_eq!(routes.acknowledge(7, 3), Some(18));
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
