use super::*;
use crate::linux::LinuxBackend;
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{
            AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, InputFocus, PropMode,
            WindowClass,
        },
        Event,
    },
    wrapper::ConnectionExt as _,
    COPY_DEPTH_FROM_PARENT, CURRENT_TIME,
};

struct InputRoute {
    engine: Engine,
    backend: LinuxBackend,
    events: Sender<InputEvent>,
    observed: Receiver<InputEvent>,
}

impl InputRoute {
    fn command(&mut self, command: InputCommand) {
        handle(
            &mut self.engine,
            &mut self.backend,
            &self.events,
            command,
            Instant::now(),
        );
    }

    fn physical(&mut self, event: PhysicalEvent) {
        self.engine.physical(event, Instant::now());
        if let Err(error) = drain(&mut self.engine, &mut self.backend, &self.events) {
            fault(&mut self.engine, &mut self.backend, &self.events, error);
        }
    }

    fn button(&mut self, pressed: bool) {
        self.pad_button(Button::South, pressed);
    }

    fn pad_button(&mut self, button: Button, pressed: bool) {
        self.physical(PhysicalEvent::Button {
            device: 1,
            button,
            pressed,
        });
    }

    fn begin(&mut self, generation: u64) {
        self.command(InputCommand::BeginFocus {
            generation,
            seat_sequence: None,
        });
        assert_eq!(
            self.observed.try_recv().unwrap(),
            InputEvent::Stopped { generation },
        );
    }

    fn confirm(&mut self, generation: u64, window: u32, preset: &Preset) {
        self.command(InputCommand::ConfirmFocus {
            seat_sequence: None,
            generation,
            target: Target::Game { window },
            preset: preset.clone(),
            keyboard_capture: None,
        });
    }
}

#[test]
#[ignore = "requires a private Xvfb display"]
fn two_x11_windows_100_round_trips_route_chords_without_leaking_keys() {
    let (_server, display) = crate::tests::x11::start();
    let (connection, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = connection.setup().roots[screen].root;
    let windows = [0, 400].map(|x| {
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                root,
                x,
                0,
                400,
                300,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE),
            )
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(window).unwrap().check().unwrap();
        window
    });
    let base = connection
        .intern_atom(false, b"GAMESCOPE_FOCUSED_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let focus = |window| {
        connection
            .change_property32(PropMode::REPLACE, root, base, AtomEnum::CARDINAL, &[window])
            .unwrap()
            .check()
            .unwrap();
        connection
            .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(
            connection.get_input_focus().unwrap().reply().unwrap().focus,
            window
        );
    };
    let keys = || {
        connection.get_input_focus().unwrap().reply().unwrap();
        std::iter::from_fn(|| connection.poll_for_event().unwrap())
            .filter_map(|event| match event {
                Event::KeyPress(event) => Some((event.event, event.detail, true)),
                Event::KeyRelease(event) => Some((event.event, event.detail, false)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let min = connection.setup().min_keycode;
    let keyboard = connection
        .get_keyboard_mapping(min, connection.setup().max_keycode - min + 1)
        .unwrap()
        .reply()
        .unwrap();
    let code = |keysym| {
        min + keyboard
            .keysyms
            .chunks_exact(usize::from(keyboard.keysyms_per_keycode))
            .position(|level| level[0] == keysym)
            .unwrap() as u8
    };
    let chord_codes = [(code(0xffe3), code(0x61)), (code(0xffe1), code(0x62))];
    let presets = [[Key::Control, Key::A], [Key::Shift, Key::B]].map(|keys| {
        let mut preset = Preset::desktop();
        preset
            .bindings
            .insert(Button::South, Binding::Chord { keys: keys.into() });
        preset.bindings.insert(
            Button::North,
            Binding::System {
                action: SystemAction::Mute,
            },
        );
        preset.fn_bindings.insert(
            Button::Down,
            Binding::SwitchApplication {
                id: "monitor.desktop".into(),
            },
        );
        preset.compile_applications(11).unwrap();
        preset
    });
    let (events, observed) = mpsc::channel();
    let mut route = InputRoute {
        engine: Engine::default(),
        backend: LinuxBackend::new(InputOptions {
            system_keys: Default::default(),
            display: Some(display),
            devices: Vec::new(),
        })
        .unwrap(),
        events,
        observed,
    };
    let info = DeviceInfo {
        id: 1,
        name: "fixture pad".into(),
        path: "synthetic".into(),
        buttons: vec![Button::South, Button::North, Button::BackLeft, Button::Down],
        axes: Vec::new(),
    };
    route.physical(PhysicalEvent::Connect {
        info: info.clone(),
        held: Vec::new(),
        axes: [0.0; 6],
    });
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::DeviceAdded(info)
    );
    focus(windows[0]);
    let mut generation = 1;
    route.begin(generation);
    route.confirm(generation, windows[0], &presets[0]);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::FocusReady { generation }
    );

    for round in 0..100 {
        for (from, to) in [(0, 1), (1, 0)] {
            let (modifier, key) = chord_codes[from];
            let source = windows[from];
            route.button(true);
            assert_eq!(
                keys(),
                [(source, modifier, true), (source, key, true)],
                "chord press in round {round}, direction {from} to {to}"
            );

            generation += 1;
            route.begin(generation);
            assert_eq!(
                keys(),
                [(source, key, false), (source, modifier, false)],
                "chord release in round {round}, direction {from} to {to}"
            );
            focus(windows[to]);
            route.confirm(generation - 1, source, &presets[from]);
            assert!(
                route.observed.try_recv().is_err(),
                "accepted stale focus in round {round}"
            );
            route.confirm(generation, windows[to], &presets[to]);
            assert_eq!(
                route.observed.try_recv().unwrap(),
                InputEvent::FocusReady { generation }
            );
            route.button(false);
            assert!(
                keys().is_empty(),
                "held button leaked on handoff in round {round}"
            );
        }
    }

    // A staged keyboard lease has no interval in which a held game chord can
    // leak. Updating the lease must also cancel a UI press without typing it.
    generation += 1;
    route.begin(generation);
    let mut table = InputRoutes::new(1);
    let foreground = InputOwner {
        layer: InputLayer::Foreground,
        instance: 1,
    };
    let keyboard = InputOwner {
        layer: InputLayer::Keyboard,
        instance: 2,
    };
    table
        .set(foreground, &[InputRule::receive(InputMask::ALL)])
        .unwrap();
    table
        .set(keyboard, &[InputRule::receive(InputMask::GAMEPAD)])
        .unwrap();
    let snapshot = |routes: InputRoutes| InputCommand::SetRoutes {
        generation,
        routes: Box::new(routes),
    };
    route.command(snapshot(table.clone()));
    assert!(route.observed.try_recv().is_err());
    route.confirm(generation, windows[0], &presets[0]);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::RoutesReady {
            generation,
            revision: 1
        }
    );
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::FocusReady { generation }
    );
    route.button(true);
    let input = |phase| InputEvent::Routed {
        generation,
        owner: keyboard,
        action: RoutedAction::Navigation(Navigation::Confirm),
        pressed_at: None,
        phase,
    };
    assert_eq!(route.observed.try_recv().unwrap(), input(InputPhase::Press));
    route.command(InputCommand::RoutedKey {
        generation,
        revision: 1,
        key: Key::A,
        ctrl: false,
        alt: false,
        shift: false,
    });
    let key = chord_codes[0].1;
    assert_eq!(keys(), [(windows[0], key, true), (windows[0], key, false)]);
    table.revision = 2;
    table.disable(keyboard).unwrap();
    route.command(snapshot(table));
    assert_eq!(
        route.observed.try_recv().unwrap(),
        input(InputPhase::Cancel)
    );
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::RoutesReady {
            generation,
            revision: 2
        }
    );
    route.button(false);
    route.command(InputCommand::RoutedKey {
        generation,
        revision: 1,
        key: Key::A,
        ctrl: false,
        alt: false,
        shift: false,
    });
    assert!(keys().is_empty());
    assert!(route.observed.try_recv().is_err());

    // The actual keyboard focus can move before the compositor updates its base property.
    connection
        .set_input_focus(InputFocus::PARENT, windows[1], CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    route.button(true);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::OutputLost {
            generation,
            reason: OutputLoss::FocusChanged,
        }
    );
    assert!(route.observed.try_recv().is_err());
    route.button(false);
    assert!(keys().is_empty());
    assert_eq!(
        connection.query_keymap().unwrap().reply().unwrap().keys,
        [0; 32]
    );

    // A system-only batch must also verify both X11 and Gamescope focus.
    generation += 1;
    focus(windows[0]);
    route.begin(generation);
    route.confirm(generation, windows[0], &presets[0]);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::FocusReady { generation }
    );
    route.pad_button(Button::North, true);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::System {
            generation,
            action: SystemAction::Mute
        }
    );
    route.pad_button(Button::North, false);
    route.pad_button(Button::BackLeft, true);
    route.pad_button(Button::Down, true);
    route.pad_button(Button::Down, false);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::System {
            generation,
            action: SystemAction::SwitchApplication {
                version: 11,
                index: 0
            },
        }
    );
    assert!(route.observed.try_recv().is_err());
    assert!(keys().is_empty());
    connection
        .change_property32(
            PropMode::REPLACE,
            root,
            base,
            AtomEnum::CARDINAL,
            &[windows[1]],
        )
        .unwrap()
        .check()
        .unwrap();
    route.pad_button(Button::Down, true);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::OutputLost {
            generation,
            reason: OutputLoss::FocusChanged,
        }
    );
    assert!(route.observed.try_recv().is_err());

    // The passive keyboard retains the original native game's X11 focus lease.
    focus(windows[0]);
    generation += 1;
    route.begin(generation);
    let token = 87;
    route.command(InputCommand::ConfirmFocus {
        seat_sequence: None,
        generation,
        target: Target::Game { window: windows[0] },
        preset: Preset::mapped_xbox(),
        keyboard_capture: Some(token),
    });
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::KeyboardCaptureReady { generation, token }
    );
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::FocusReady { generation }
    );
    route.pad_button(Button::LeftTrigger, true);
    let pad = |pressed| InputEvent::KeyboardPad {
        generation,
        token,
        action: Navigation::Top,
        pressed,
    };
    assert_eq!(route.observed.try_recv().unwrap(), pad(true));
    assert!(keys().is_empty());
    let touch = |generation| InputCommand::TouchKey {
        generation,
        key: Key::A,
        ctrl: true,
        alt: false,
        shift: false,
    };
    route.command(touch(generation - 1));
    assert!(keys().is_empty());
    route.command(touch(generation));
    let (modifier, key) = chord_codes[0];
    assert_eq!(
        keys(),
        [
            (windows[0], modifier, true),
            (windows[0], key, true),
            (windows[0], key, false),
            (windows[0], modifier, false),
        ]
    );
    focus(windows[1]);
    route.command(touch(generation));
    assert!(keys().is_empty());
    assert_eq!(route.observed.try_recv().unwrap(), pad(false));
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::KeyboardPadReset { generation, token }
    );
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::OutputLost {
            generation,
            reason: OutputLoss::FocusChanged,
        }
    );
    assert!(route.observed.try_recv().is_err());

    // An unmapped target loses its active lease immediately, releasing any XTest keys.
    generation += 1;
    focus(windows[0]);
    route.begin(generation);
    route.confirm(generation, windows[0], &presets[0]);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::FocusReady { generation },
    );
    route.button(true);
    assert_eq!(keys().len(), 2);
    connection
        .unmap_window(windows[0])
        .unwrap()
        .check()
        .unwrap();
    focus(windows[1]);
    route.button(false);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::OutputLost {
            generation,
            reason: OutputLoss::TargetGone,
        },
    );
    assert!(route.observed.try_recv().is_err());
    assert!(keys().iter().all(|(_, _, pressed)| !pressed));
    assert_eq!(
        connection.query_keymap().unwrap().reply().unwrap().keys,
        [0; 32]
    );

    // Destroying the old target while releasing it still allows a fresh handoff.
    connection.map_window(windows[0]).unwrap().check().unwrap();
    focus(windows[0]);
    generation += 1;
    route.begin(generation);
    route.confirm(generation, windows[0], &presets[0]);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::FocusReady { generation },
    );
    route.button(true);
    assert_eq!(keys().len(), 2);
    connection
        .destroy_window(windows[0])
        .unwrap()
        .check()
        .unwrap();
    focus(windows[1]);
    generation += 1;
    route.begin(generation);
    assert!(keys().iter().all(|(_, _, pressed)| !pressed));
    assert_eq!(
        connection.query_keymap().unwrap().reply().unwrap().keys,
        [0; 32]
    );
    route.confirm(generation, windows[1], &presets[1]);
    assert_eq!(
        route.observed.try_recv().unwrap(),
        InputEvent::FocusReady { generation },
    );
    route.button(false);
    assert!(keys().is_empty());
    route.button(true);
    let (modifier, key) = chord_codes[1];
    assert_eq!(
        keys(),
        [(windows[1], modifier, true), (windows[1], key, true)]
    );
    route.button(false);
}
