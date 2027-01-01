use super::*;

#[test]
fn dark_screen_retires_an_accepted_bottom_contact() {
    let mut engine = Engine::default();
    let now = Instant::now();
    focus(&mut engine, UI, Preset::desktop());
    engine.configure(InputCommand::SetBottomState(BottomState::On), now);
    engine.configure(
        InputCommand::BottomContacts {
            generation: 1,
            sequence: 1,
            count: 1,
            editor: Some(11),
        },
        now,
    );
    engine.configure(InputCommand::SetMainAwake(false), now);
    engine.configure(InputCommand::SetMainAwake(true), now);
    take(&mut engine);
    engine.configure(
        InputCommand::BottomEditorKey {
            generation: 1,
            sequence: 1,
            token: 11,
            key: Key::A,
            ctrl: false,
            alt: false,
            shift: false,
        },
        now,
    );
    assert_eq!(take(&mut engine), (vec![], vec![]));
}

#[test]
fn changing_focus_retires_the_previous_layout_observer() {
    let mut engine = Engine::default();
    let now = Instant::now();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    engine.configure(InputCommand::ObserveDevice(Some(1)), now);
    focus(&mut engine, GAME, Preset::desktop());
    take(&mut engine);
    button(&mut engine, 1, Button::South, true, now);
    assert_eq!(take(&mut engine), (vec![], vec![key(Key::Enter, true)]));
}

fn owner(layer: InputLayer, instance: u64) -> InputOwner {
    InputOwner { layer, instance }
}

fn routes(revision: u64) -> InputRoutes {
    let mut table = InputRoutes::new(revision);
    table
        .set(
            owner(InputLayer::Foreground, 1),
            &[InputRule::receive(InputMask::ALL)],
        )
        .unwrap();
    table
}

fn install(engine: &mut Engine, routes: InputRoutes, now: Instant) {
    engine.configure(
        InputCommand::SetRoutes {
            generation: engine.generation,
            routes: Box::new(routes),
        },
        now,
    );
}

#[test]
fn buffered_press_cannot_migrate_to_a_new_owner_or_cancel_an_unchanged_direction() {
    let now = Instant::now();
    let mut engine = super::gestures::handheld(now, UI, Preset::desktop());
    install(&mut engine, routes(1), now);
    button(&mut engine, 1, Button::Down, true, now);
    take(&mut engine);
    let mut table = routes(2);
    table
        .set(
            owner(InputLayer::Sidebar, 4),
            &[InputRule::receive(InputMask::ABXY)],
        )
        .unwrap();
    install(&mut engine, table.clone(), at(now, 10));
    table.revision = 3;
    install(&mut engine, table, at(now, 20));
    take(&mut engine);
    let delayed = |button, pressed, ms| PhysicalEvent::Timed {
        device: 1,
        at: at(now, ms),
        sample: DeviceSample::Button { button, pressed },
    };
    engine.physical(delayed(Button::South, true, 5), at(now, 30));
    engine.physical(delayed(Button::South, true, 11), at(now, 30));
    engine.physical(delayed(Button::South, false, 12), at(now, 30));
    assert_eq!(take(&mut engine), (vec![], vec![]));
    engine.repeat_navigation(at(now, 361));
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::Routed {
            owner: InputOwner {
                layer: InputLayer::Foreground,
                ..
            },
            action: RoutedAction::Navigation(Navigation::Down),
            phase: InputPhase::Repeat,
            ..
        }]
    ));
    // A new revision with an unchanged owner must not retire this press.
    engine.physical(delayed(Button::South, true, 15), at(now, 362));
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::Routed {
            owner: InputOwner {
                layer: InputLayer::Sidebar,
                ..
            },
            phase: InputPhase::Press,
            ..
        }]
    ));
}

#[test]
fn buffered_axes_rearm_only_after_center_and_the_other_stick_stays_live() {
    let now = Instant::now();
    let mut engine = super::gestures::handheld(now, GAME, Preset::mapped_xbox());
    install(&mut engine, routes(1), now);
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(1);
    engine.set_mapped_active(true);
    let mut table = routes(2);
    let sidebar = owner(InputLayer::Sidebar, 1);
    table
        .set(
            sidebar,
            &[InputRule::receive(
                InputMask::LEFT_STICK | InputMask::axis(Axis::LeftTrigger),
            )],
        )
        .unwrap();
    install(&mut engine, table.clone(), at(now, 10));
    table.revision = 3;
    table.disable(sidebar).unwrap();
    install(&mut engine, table, at(now, 20));
    take(&mut engine);
    let frame = |engine: &mut Engine, ms, raw| {
        let mut events = [Axis::LeftY, Axis::RightX, Axis::LeftTrigger]
            .map(|axis| PhysicalEvent::Timed {
                device: 1,
                at: at(now, ms),
                sample: DeviceSample::Axis {
                    axis,
                    raw,
                    normalized: if raw == 0 { 0. } else { 1. },
                },
            })
            .to_vec();
        engine.mapped_frame(1, &mut events, at(now, 100));
        take(engine)
    };
    assert_eq!(
        frame(&mut engine, 5, 255),
        (vec![], vec![OutputEvent::RawAxis(Axis::RightX, 255)])
    );
    assert_eq!(
        frame(&mut engine, 30, 254),
        (vec![], vec![OutputEvent::RawAxis(Axis::RightX, 254)])
    );
    frame(&mut engine, 40, 0);
    assert_eq!(frame(&mut engine, 50, 255).1.len(), 3);
}

#[test]
fn buffered_unclocked_modifier_is_not_applied_before_the_mapped_frame() {
    let now = Instant::now();
    let mut preset = Preset::mapped_xbox();
    preset.fn_button = Some(Button::BackLeft);
    preset.fn_bindings.insert(Button::South, Binding::Disabled);
    let mut engine = super::gestures::handheld(now, GAME, preset);
    install(&mut engine, routes(1), now);
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(1);
    engine.set_mapped_active(true);
    let mut table = routes(2);
    let sidebar = owner(InputLayer::Sidebar, 1);
    table
        .set(sidebar, &[InputRule::receive(InputMask::BACK_BUTTONS)])
        .unwrap();
    install(&mut engine, table.clone(), at(now, 10));
    table.revision = 3;
    table.disable(sidebar).unwrap();
    install(&mut engine, table, at(now, 20));
    take(&mut engine);
    let mut buffered = vec![PhysicalEvent::Buffered {
        device: 2,
        at: at(now, 5),
        sample: DeviceSample::Button {
            button: Button::BackLeft,
            pressed: true,
        },
    }];
    engine.mapped_frame(2, &mut buffered, at(now, 30));
    button(&mut engine, 1, Button::South, true, at(now, 31));
    assert_eq!(
        take(&mut engine),
        (
            vec![],
            vec![OutputEvent::Button(
                OutputButton::Gamepad(Button::South),
                true
            )]
        )
    );
}

#[test]
fn buffered_keyboard_capture_neither_imports_nor_exports_old_presses() {
    let now = Instant::now();
    let mut engine = super::gestures::handheld(now, GAME, Preset::desktop());
    for token in [4, 5, 0] {
        let pressed_at = Instant::now() - Duration::from_millis(1);
        assert!(engine.keyboard_capture(1, token));
        take(&mut engine);
        for pressed in [true, false] {
            engine.physical(
                PhysicalEvent::Timed {
                    device: 1,
                    at: pressed_at,
                    sample: DeviceSample::Button {
                        button: Button::South,
                        pressed,
                    },
                },
                Instant::now(),
            );
        }
        assert_eq!(take(&mut engine), (vec![], vec![]));
        button(&mut engine, 1, Button::South, true, now);
        button(&mut engine, 1, Button::South, false, now);
        let (events, outputs) = take(&mut engine);
        assert_eq!(events.len() + outputs.len(), 2);
    }
}

#[test]
fn keyboard_close_needs_both_halves_of_the_chord_on_the_same_lease() {
    let now = Instant::now();
    for mask in [
        InputMask::button(Button::BackLeft),
        InputMask::button(Button::East),
        InputMask::button(Button::West),
        InputMask::button(Button::BackLeft) | InputMask::button(Button::East),
    ] {
        let mut engine =
            gestures::handheld(now, GAME, shortcuts::with_shortcuts(Preset::desktop()));
        let mut table = routes(1);
        table
            .set(owner(InputLayer::Keyboard, 2), &[InputRule::receive(mask)])
            .unwrap();
        install(&mut engine, table, now);
        take(&mut engine);
        button(&mut engine, 2, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::East, true, now);
        let (events, output) = take(&mut engine);
        assert!(output.is_empty());
        if mask == InputMask::button(Button::BackLeft) | InputMask::button(Button::East) {
            assert_eq!(
                events,
                [InputEvent::System {
                    generation: 1,
                    action: SystemAction::ToggleKeyboard
                }]
            );
        } else {
            assert!(events.is_empty());
        }
    }
}

#[test]
fn switch_never_crosses_overlay_ownership_or_the_keyboard_close_path() {
    let now = Instant::now();
    for layer in [
        InputLayer::Keyboard,
        InputLayer::Sidebar,
        InputLayer::Multitask,
    ] {
        let mut engine = gestures::handheld(now, UI, shortcuts::with_shortcuts(Preset::desktop()));
        install(&mut engine, routes(1), now);
        let overlay = owner(layer, 2);
        let mut table = routes(2);
        table
            .set(overlay, &[InputRule::receive(InputMask::GAMEPAD)])
            .unwrap();
        button(&mut engine, 2, Button::BackLeft, true, now);
        install(&mut engine, table.clone(), now);
        take(&mut engine);
        let tap = |engine: &mut Engine, key| {
            button(engine, 1, key, true, now);
            button(engine, 1, key, false, now);
            take(engine).0
        };
        let before = tap(&mut engine, Button::Down);
        button(&mut engine, 2, Button::BackLeft, false, now);
        button(&mut engine, 2, Button::BackLeft, true, now);
        let after = tap(&mut engine, Button::Down);
        let close = tap(&mut engine, Button::East);
        if layer == InputLayer::Keyboard {
            assert!(before.is_empty() && after.is_empty());
            assert_eq!(
                close,
                [InputEvent::System {
                    generation: 1,
                    action: SystemAction::ToggleKeyboard
                }]
            );
        } else {
            for events in [before, after, close] {
                assert_eq!(events.len(), 2);
                assert!(events
                    .iter()
                    .all(|e| matches!(e, InputEvent::Routed { owner, .. } if *owner == overlay)));
            }
        }
        table.revision = 3;
        table.disable(overlay).unwrap();
        install(&mut engine, table, now);
        take(&mut engine);
        assert!(tap(&mut engine, Button::Down)
            .iter()
            .all(|e| matches!(e, InputEvent::Routed { .. })));
    }
}

#[test]
fn repeated_up_with_the_original_fn_held_does_not_move_the_keyboard() {
    let now = Instant::now();
    for (target, preset) in [
        (UI, Preset::desktop()),
        (GAME, Preset::desktop()),
        (GAME, Preset::mapped_xbox()),
    ] {
        let mut engine = Engine::default();
        attach_at(
            &mut engine,
            1,
            "inputplumber:keyboard",
            vec![],
            [0.; 6],
            now,
        );
        attach_at(&mut engine, 2, "inputplumber:xb360", vec![], [0.; 6], now);
        attach(&mut engine, 3, vec![], [0.; 6], now);
        focus(&mut engine, target, with_keyboard(preset));
        install(&mut engine, routes(1), now);
        if engine.mapped_mode() {
            engine.set_mapped_sources(Some([2, 1]));
            engine.private_route.request = Some(1);
            engine.set_mapped_active(true);
        }
        take(&mut engine);
        button(&mut engine, 1, Button::BackLeft, true, now);
        button(&mut engine, 2, Button::Up, true, now);
        assert!(matches!(
            take(&mut engine).0.as_slice(),
            [InputEvent::System {
                action: SystemAction::ToggleKeyboard,
                ..
            } | InputEvent::MappedSystem {
                request: 1,
                action: SystemAction::ToggleKeyboard,
                ..
            }]
        ));
        let mut table = routes(2);
        let keyboard = owner(InputLayer::Keyboard, 3);
        table
            .set(keyboard, &[InputRule::receive(InputMask::GAMEPAD)])
            .unwrap();
        install(&mut engine, table, now);
        button(&mut engine, 2, Button::Up, false, now);
        take(&mut engine);
        button(&mut engine, 2, Button::Up, true, now);
        engine.repeat_navigation(at(now, 400));
        button(&mut engine, 2, Button::Up, false, at(now, 401));
        let (events, outputs) = take(&mut engine);
        assert!(outputs.is_empty());
        assert!(events.iter().all(|e| matches!(
            e,
            InputEvent::System {
                action: SystemAction::ToggleKeyboard,
                ..
            }
        )));
        // The held modifier belongs only to this handheld.
        for id in [3, 2] {
            if id == 2 {
                button(&mut engine, 1, Button::BackLeft, false, at(now, 402));
            }
            button(&mut engine, id, Button::Up, true, at(now, 403));
            button(&mut engine, id, Button::Up, false, at(now, 404));
            let events = take(&mut engine).0;
            assert_eq!(events.len(), 2);
            for (event, phase) in events
                .into_iter()
                .zip([InputPhase::Press, InputPhase::Release])
            {
                assert_eq!(
                    event,
                    InputEvent::Routed {
                        generation: 1,
                        owner: keyboard,
                        action: RoutedAction::Navigation(Navigation::Up),
                        pressed_at: None,
                        phase,
                    }
                );
            }
        }
    }
}

#[test]
fn keyboard_request_retires_only_pad_references_to_the_shared_mouse_button() {
    let now = Instant::now();
    for grant in [true, false] {
        let mut engine = Engine::default();
        attach(&mut engine, 1, vec![], [0.; 6], now);
        focus(&mut engine, GAME, with_keyboard(Preset::desktop()));
        install(&mut engine, routes(1), now);
        engine.configure(InputCommand::SetBottomState(BottomState::On), now);
        engine.configure(
            InputCommand::BottomContacts {
                generation: 1,
                sequence: 1,
                count: 1,
                editor: None,
            },
            now,
        );
        let bottom = |pressed| InputCommand::BottomAction {
            generation: 1,
            sequence: 1,
            action: BottomAction::MouseButton {
                button: MouseButton::Left,
                pressed,
            },
        };
        engine.configure(bottom(true), now);
        button(&mut engine, 1, Button::LeftShoulder, true, now);
        assert_eq!(take(&mut engine).1, [mouse(true)]);
        button(&mut engine, 1, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::Up, true, now);
        assert!(take(&mut engine).1.is_empty());
        if grant {
            let mut table = routes(2);
            table
                .set(
                    owner(InputLayer::Keyboard, 2),
                    &[InputRule::receive(InputMask::GAMEPAD)],
                )
                .unwrap();
            install(&mut engine, table, now);
        } else {
            engine.tick_timeouts(at(now, 501));
        }
        button(&mut engine, 1, Button::LeftShoulder, false, at(now, 510));
        assert!(take(&mut engine).1.is_empty());
        engine.configure(bottom(false), at(now, 520));
        assert_eq!(take(&mut engine).1, [mouse(false)]);
    }
}

#[test]
fn mapped_pause_still_allows_the_last_bottom_mouse_release() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, with_keyboard(Preset::mapped_xbox()));
    install(&mut engine, routes(1), now);
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(1);
    engine.set_mapped_active(true);
    engine.configure(InputCommand::SetBottomState(BottomState::On), now);
    engine.configure(
        InputCommand::BottomContacts {
            generation: 1,
            sequence: 9,
            count: 1,
            editor: None,
        },
        now,
    );
    let mouse_edge = |pressed| InputCommand::BottomAction {
        generation: 1,
        sequence: 9,
        action: BottomAction::MouseButton {
            button: MouseButton::Left,
            pressed,
        },
    };
    engine.configure(mouse_edge(true), now);
    assert_eq!(take(&mut engine).1, [mouse(true)]);
    button(&mut engine, 1, Button::BackLeft, true, now);
    button(&mut engine, 1, Button::Up, true, now);
    engine.set_mapped_active(false);
    let (events, outputs) = take(&mut engine);
    assert!(matches!(
        events.as_slice(),
        [InputEvent::MappedSystem {
            action: SystemAction::ToggleKeyboard,
            request: 1,
            ..
        }]
    ));
    assert!(outputs.is_empty());
    engine.configure(mouse_edge(false), now);
    assert_eq!(take(&mut engine).1, [mouse(false)]);
    engine.configure(mouse_edge(true), now);
    assert!(take(&mut engine).1.is_empty());
}

#[test]
fn a_missing_observation_channel_reports_loss_only_for_a_new_request() {
    let mut engine = Engine::default();
    let now = Instant::now();
    focus(&mut engine, UI, Preset::desktop());
    install(&mut engine, routes(1), now);
    take(&mut engine);
    let observation = Observation {
        device: 8,
        generation: 3,
    };
    let start = InputCommand::StartObservation {
        generation: 1,
        observation,
    };
    engine.configure(start.clone(), now);
    engine.configure(start, now);
    assert_eq!(
        take(&mut engine).0,
        [InputEvent::ObservationLost(observation)]
    );
}

#[test]
fn resync_notifies_the_exact_observer_before_normal_input_resumes() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach_at(
        &mut engine,
        1,
        "inputplumber:keyboard",
        vec![],
        [0.; 6],
        now,
    );
    attach_at(&mut engine, 2, "inputplumber:xb360", vec![], [0.; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    install(&mut engine, routes(1), now);
    let observation = Observation {
        device: 2,
        generation: 5,
    };
    engine.configure(
        InputCommand::StartObservation {
            generation: 1,
            observation,
        },
        now,
    );
    take(&mut engine);
    engine.physical(
        PhysicalEvent::Resynchronized {
            device: 1,
            held: vec![],
            axes: [0.; 6],
        },
        now,
    );
    button(&mut engine, 2, Button::South, true, now);
    assert_eq!(
        take(&mut engine).0,
        [
            InputEvent::ObservationLost(observation),
            InputEvent::Routed {
                generation: 1,
                owner: owner(InputLayer::Foreground, 1),
                action: RoutedAction::Navigation(Navigation::Confirm),
                pressed_at: None,
                phase: InputPhase::Press,
            },
        ]
    );
}

#[test]
fn partial_takeover_preserves_other_sources_and_blocks_replay() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, Preset::desktop());
    install(&mut engine, routes(1), now);
    for b in [Button::LeftShoulder, Button::RightShoulder, Button::Right] {
        button(&mut engine, 1, b, true, now);
    }
    assert_eq!(take(&mut engine).1, [mouse(true), key(Key::Right, true)]);
    let sidebar = owner(InputLayer::Sidebar, 2);
    let mut next = routes(2);
    next.set(
        sidebar,
        &[InputRule::receive(InputMask::button(Button::LeftShoulder))],
    )
    .unwrap();
    install(&mut engine, next, now);
    assert!(take(&mut engine).1.is_empty());
    button(&mut engine, 1, Button::RightShoulder, false, now);
    assert_eq!(take(&mut engine).1, [mouse(false)]);
    let mut next = routes(3);
    next.set(sidebar, &[InputRule::receive(InputMask::ALL)])
        .unwrap();
    install(&mut engine, next, now);
    assert_eq!(take(&mut engine).1, [key(Key::Right, false)]);
    let mut next = routes(4);
    next.disable(sidebar).unwrap();
    install(&mut engine, next, now);
    button(&mut engine, 1, Button::Right, true, now);
    button(&mut engine, 1, Button::Right, false, now);
    assert!(take(&mut engine).1.is_empty());
    button(&mut engine, 1, Button::Right, true, now);
    assert_eq!(take(&mut engine).1, [key(Key::Right, true)]);
}

#[test]
fn replaced_or_hidden_layer_cancels_instead_of_clicking() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    let first = owner(InputLayer::Sidebar, 2);
    let second = owner(InputLayer::Sidebar, 3);
    let plan = |rev, receiver| {
        let mut table = routes(rev);
        table
            .set(receiver, &[InputRule::receive(InputMask::ALL)])
            .unwrap();
        table
    };
    install(&mut engine, plan(1, first), now);
    button(&mut engine, 1, Button::South, true, now);
    let event = |owner, phase| InputEvent::Routed {
        generation: 1,
        owner,
        action: RoutedAction::Navigation(Navigation::Confirm),
        pressed_at: None,
        phase,
    };
    assert!(take(&mut engine)
        .0
        .contains(&event(first, InputPhase::Press)));
    install(&mut engine, plan(2, second), now);
    let events = take(&mut engine).0;
    assert!(events.contains(&event(first, InputPhase::Cancel)));
    assert!(!events.contains(&event(first, InputPhase::Release)));
    button(&mut engine, 1, Button::South, false, now);
    install(&mut engine, plan(3, first), now);
    let mut stale = routes(4);
    stale.disable(first).unwrap();
    install(&mut engine, stale, now);
    engine.configure(
        InputCommand::SetRoutes {
            generation: 0,
            routes: Box::new(plan(5, first)),
        },
        now,
    );
    button(&mut engine, 1, Button::South, true, now);
    assert_eq!(take(&mut engine).0, [event(second, InputPhase::Press)]);
    engine.configure(InputCommand::SetMainAwake(false), now);
    assert!(take(&mut engine)
        .0
        .contains(&event(second, InputPhase::Cancel)));
}

#[test]
fn observation_requires_a_fresh_generation_and_neutral_device() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    let first = Observation {
        device: 1,
        generation: 1,
    };
    let second = Observation {
        device: 1,
        generation: 2,
    };
    let start = |observation| InputCommand::StartObservation {
        generation: 1,
        observation,
    };
    engine.configure(start(first), now);
    axis(&mut engine, 1, Axis::LeftX, 0.9, now);
    engine.configure(InputCommand::StopObservation(first), now);
    engine.configure(start(second), now);
    engine.configure(start(first), now);
    engine.configure(InputCommand::StopObservation(first), now);
    engine.configure(InputCommand::ObserveDevice(None), now);
    take(&mut engine);
    axis(&mut engine, 1, Axis::LeftX, 1.0, now);
    axis(&mut engine, 1, Axis::LeftX, 0.0, now);
    assert!(take(&mut engine).0.is_empty());
    axis(&mut engine, 1, Axis::LeftX, 0.65, now);
    assert_eq!(
        take(&mut engine).0,
        [InputEvent::Observed {
            observation: second,
            sample: DeviceSample::Axis {
                axis: Axis::LeftX,
                raw: 0,
                normalized: 0.65,
            },
        }]
    );
    engine.configure(InputCommand::StopObservation(second), now);
    engine.configure(start(second), now);
    button(&mut engine, 1, Button::South, true, now);
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::Navigate { pressed: true, .. }]
    ));
}

#[test]
fn quick_access_binds_before_release_and_never_substitutes_the_latest_banner() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach_at(
        &mut engine,
        1,
        "inputplumber:keyboard",
        vec![],
        [0.; 6],
        now,
    );
    focus(&mut engine, GAME, Preset::mapped_xbox());
    engine.set_mapped_sources(Some([2, 1]));
    let notice = |generation| {
        std::sync::Arc::new(Notice {
            id: "same-id".into(),
            generation,
            visible_until: at(now, 100),
        })
    };
    let a = notice(1);
    let b = notice(2);
    let record = |time, n| InputCommand::RecordSidebarBanner {
        changed_at: at(now, time),
        banner: SidebarBanner::Visible(n),
    };
    engine.configure(record(1, a.clone()), at(now, 1));
    engine.configure(record(5, b.clone()), at(now, 5));
    take(&mut engine);
    engine.physical(
        PhysicalEvent::Timed {
            device: 1,
            at: at(now, 3),
            sample: DeviceSample::Button {
                button: Button::QuickAccess,
                pressed: true,
            },
        },
        at(now, 6),
    );
    engine.configure(record(7, notice(3)), at(now, 7));
    button(&mut engine, 1, Button::BackLeft, true, at(now, 8));
    button(&mut engine, 1, Button::QuickAccess, false, at(now, 9));
    let events = take(&mut engine).0;
    let [InputEvent::SidebarGesture {
        press,
        fn_held: true,
    }] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert_eq!(press.banner, SidebarBanner::Visible(a.clone()));
    assert!(press.resolve(Some(&b), at(now, 9)).is_none());
    assert!(press.resolve(Some(&a), at(now, 100)).is_none());
    assert_eq!(
        press.resolve(Some(&a), at(now, 9)),
        Some(SidebarTarget::Notice(&a))
    );
    button(&mut engine, 1, Button::QuickAccess, true, at(now, 10));
    button(&mut engine, 1, Button::QuickAccess, false, at(now, 11));
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::SidebarGesture {
            press: SidebarPress {
                banner: SidebarBanner::Unknown,
                ..
            },
            ..
        }]
    ));
}

#[test]
fn sidebar_timeline_never_guesses_outside_its_history() {
    let now = Instant::now();
    let mut timeline = SidebarTimeline::default();
    let capture = |t: &SidebarTimeline, ms| {
        t.capture(
            4,
            1,
            SidebarSource::XShortcut {
                source_generation: 7,
                event_ms: u32::MAX,
            },
            Some(at(now, ms)),
        )
    };
    timeline.record(now, SidebarBanner::None);
    let ordinary = capture(&timeline, 2);
    let n = std::sync::Arc::new(Notice {
        id: "new".into(),
        generation: 2,
        visible_until: at(now, 80),
    });
    timeline.record(at(now, 3), SidebarBanner::Visible(n.clone()));
    assert_eq!(
        ordinary.resolve(Some(&n), at(now, 702)),
        Some(SidebarTarget::Sidebar)
    );
    assert!(ordinary.resolve(Some(&n), at(now, 703)).is_none());
    for ms in 4..25 {
        timeline.record(at(now, ms), SidebarBanner::None);
    }
    assert_eq!(capture(&timeline, 2).banner, SidebarBanner::Unknown);
    timeline.record(at(now, 10), SidebarBanner::None);
    assert_eq!(capture(&timeline, 24).banner, SidebarBanner::Unknown);
}

#[test]
fn worker_stages_the_table_then_acknowledges_a_no_change_keyboard_revision() {
    let (worker, physical, output) = spawn_simulated().unwrap();
    let recv = || worker.events.recv_timeout(Duration::from_secs(2)).unwrap();
    let send = |command| worker.send(command).unwrap();
    let press = |button, pressed| {
        physical
            .send(PhysicalEvent::Button {
                device: 1,
                button,
                pressed,
            })
            .unwrap()
    };
    send(InputCommand::BeginFocus {
        generation: 1,
        seat_sequence: None,
    });
    assert_eq!(recv(), InputEvent::Stopped { generation: 1 });
    let configure = |revision, keyboard| {
        let mut table = routes(revision);
        if keyboard {
            table
                .set(
                    owner(InputLayer::Keyboard, 2),
                    &[InputRule::receive(InputMask::GAMEPAD)],
                )
                .unwrap();
        }
        send(InputCommand::SetRoutes {
            generation: 1,
            routes: Box::new(table),
        });
    };
    let ready = |revision| InputEvent::RoutesReady {
        generation: 1,
        revision,
    };
    configure(1, false);
    send(InputCommand::ConfirmFocus {
        generation: 1,
        seat_sequence: None,
        target: GAME,
        preset: with_keyboard(Preset::desktop()),
        keyboard_capture: None,
    });
    assert_eq!(recv(), ready(1));
    assert_eq!(recv(), InputEvent::FocusReady { generation: 1 });
    physical
        .send(PhysicalEvent::Connect {
            info: DeviceInfo {
                id: 1,
                name: "fake".into(),
                path: "fake".into(),
                buttons: Button::ALL.to_vec(),
                axes: vec![],
            },
            held: vec![],
            axes: [0.; 6],
        })
        .unwrap();
    assert!(matches!(recv(), InputEvent::DeviceAdded(_)));
    for (revision, keyboard) in [(2, false), (3, true), (4, true)] {
        press(Button::BackLeft, true);
        press(Button::Up, true);
        assert_eq!(
            recv(),
            InputEvent::System {
                generation: 1,
                action: SystemAction::ToggleKeyboard
            }
        );
        configure(revision, keyboard);
        assert_eq!(recv(), ready(revision));
        press(Button::Up, false);
        press(Button::BackLeft, false);
        press(Button::South, true);
        press(Button::South, false);
        if keyboard {
            for phase in [InputPhase::Press, InputPhase::Release] {
                assert_eq!(
                    recv(),
                    InputEvent::Routed {
                        generation: 1,
                        owner: owner(InputLayer::Keyboard, 2),
                        action: RoutedAction::Navigation(Navigation::Confirm),
                        pressed_at: None,
                        phase
                    }
                );
            }
            assert!(output.try_recv().is_err());
        } else {
            for pressed in [true, false] {
                assert_eq!(
                    output.recv_timeout(Duration::from_secs(2)).unwrap(),
                    key(Key::Enter, pressed)
                );
            }
        }
    }
    send(InputCommand::Shutdown);
    worker.thread.join().unwrap();
}

#[test]
fn performance_touch_is_above_switcher_but_below_keyboard_and_sidebar() {
    use InputLayer::*;
    assert!(InputLayer::ORDER.into_iter().rev().eq([
        Foreground,
        Multitask,
        Performance,
        Keyboard,
        Sidebar
    ]));
    let mut table = routes(1);
    for layer in [Multitask, Performance, Keyboard, Sidebar] {
        let current = owner(layer, 2);
        table
            .set(current, &[InputRule::receive(InputMask::TOUCH)])
            .unwrap();
        assert_eq!(
            table.resolve(InputMask::TOUCH, Screen::Main, Some((4, 4))),
            Some(current)
        );
    }
}

#[test]
fn ambiguous_press_window_includes_intervening_changes_and_deadlines() {
    let now = Instant::now();
    let mut timeline = SidebarTimeline::default();
    timeline.record(now, SidebarBanner::None);
    let source = SidebarSource::XShortcut {
        source_generation: 8,
        event_ms: 0,
    };
    let press = |t: &SidebarTimeline, a, b| {
        t.capture_window(7, 1, source, at(now, a), at(now, b))
            .banner
    };
    let live = SidebarBanner::Visible(std::sync::Arc::new(Notice {
        id: "a".into(),
        generation: 3,
        visible_until: at(now, 14),
    }));
    timeline.record(at(now, 5), live.clone());
    assert_eq!(press(&timeline, 2, 4), SidebarBanner::None);
    assert_eq!(press(&timeline, 4, 6), SidebarBanner::Unknown);
    assert_eq!(press(&timeline, 7, 8), live);
    assert_eq!(press(&timeline, 13, 15), SidebarBanner::Unknown);
    assert_eq!(press(&timeline, 15, 17), SidebarBanner::None);
    timeline.record(at(now, 18), SidebarBanner::None);
    assert_eq!(press(&timeline, 2, 19), SidebarBanner::Unknown);
}

#[test]
fn rules_are_bounded_ordered_and_cannot_claim_reserved_buttons() {
    assert_eq!(InputLayer::ORDER.map(|l| l as u8), [90, 80, 70, 60, 50]);
    let mut table = routes(1);
    let controlled = owner(InputLayer::Keyboard, 19);
    let active = (InputMask::ABXY | InputMask::DPAD) - InputMask::button(Button::East);
    let rules = [
        InputRule::receive(active),
        InputRule {
            action: RuleAction::Pass,
            ..InputRule::receive(InputMask::TOUCH)
        },
        InputRule {
            action: RuleAction::Block,
            ..InputRule::receive(InputMask::POINTER)
        },
    ];
    for _ in 0..2 {
        table.set(controlled, &rules).unwrap();
    }
    assert_eq!(
        table.set(controlled, &[rules[0]; RULES_PER_LAYER + 1]),
        Err(RouteError::TooManyRules)
    );
    let lookup = |mask| table.resolve(mask, Screen::Main, Some((1, 1)));
    assert_eq!(lookup(InputMask::button(Button::Down)), Some(controlled));
    assert_eq!(
        lookup(InputMask::button(Button::East)),
        Some(owner(InputLayer::Foreground, 1))
    );
    assert_eq!(
        lookup(InputMask::TOUCH),
        Some(owner(InputLayer::Foreground, 1))
    );
    assert_eq!(lookup(InputMask::MOUSE), None);
    assert_eq!(lookup(InputMask::button(Button::QuickAccess)), None);
    assert_eq!(lookup(InputMask::button(Button::Home)), None);
    assert_eq!(
        table.disable(owner(InputLayer::Keyboard, 18)),
        Err(RouteError::InvalidInstance)
    );
    table.disable(controlled).unwrap();
    assert!(table.set(controlled, &rules).is_err());
}

#[test]
fn crossing_contacts_keep_their_origins_and_only_displaced_contacts_cancel() {
    let now = Instant::now();
    let mut engine = Engine::default();
    focus(&mut engine, UI, Preset::desktop());
    let keyboard = owner(InputLayer::Keyboard, 1);
    let fg = owner(InputLayer::Foreground, 1);
    let mut table = routes(1);
    let inside = InputRule {
        screen: Some(Screen::Main),
        region: Some(HitRegion {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        }),
        ..InputRule::receive(InputMask::POINTER)
    };
    table.set(keyboard, &[inside]).unwrap();
    assert_eq!(
        table.resolve(InputMask::TOUCH, Screen::Bottom, Some((99, 0))),
        Some(fg)
    );
    install(&mut engine, table.clone(), now);
    take(&mut engine);
    let send = |engine: &mut Engine, press, kind, x, phase| {
        engine.configure(
            InputCommand::Contact {
                generation: 1,
                revision: 1,
                contact: Contact {
                    press,
                    device: 1,
                    kind,
                    bottom_group: None,
                    point: (x, 0),
                },
                phase,
            },
            now,
        )
    };
    let left = ContactKind::Touch(1);
    let right = ContactKind::Touch(2);
    let mouse = ContactKind::Mouse(MouseButton::Left);
    let events = |engine: &mut Engine| {
        take(engine)
            .0
            .into_iter()
            .filter_map(|event| match event {
                InputEvent::Routed {
                    owner,
                    action: RoutedAction::Contact(c),
                    phase,
                    ..
                } => Some((owner, c.press, phase)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    send(&mut engine, 1, left, 99, InputPhase::Press);
    send(&mut engine, 2, right, 100, InputPhase::Press);
    send(&mut engine, 3, mouse, 100, InputPhase::Press);
    send(&mut engine, 1, left, 101, InputPhase::Move);
    send(&mut engine, 2, right, 50, InputPhase::Move);
    send(&mut engine, 3, mouse, 50, InputPhase::Move);
    assert_eq!(
        events(&mut engine),
        [
            (keyboard, 1, InputPhase::Press),
            (fg, 2, InputPhase::Press),
            (fg, 3, InputPhase::Press),
            (keyboard, 1, InputPhase::Move),
            (fg, 2, InputPhase::Move),
            (fg, 3, InputPhase::Move)
        ]
    );
    table.revision = 2;
    table.disable(keyboard).unwrap();
    install(&mut engine, table, now);
    send(&mut engine, 1, left, 99, InputPhase::Release);
    send(&mut engine, 1, left, 99, InputPhase::Press);
    send(&mut engine, 2, right, 50, InputPhase::Release);
    engine.physical(PhysicalEvent::Disconnect { device: 1 }, now);
    send(&mut engine, 3, mouse, 50, InputPhase::Release);
    assert_eq!(
        events(&mut engine),
        [
            (keyboard, 1, InputPhase::Cancel),
            (fg, 2, InputPhase::Release),
            (fg, 3, InputPhase::Cancel)
        ]
    );
}

#[test]
fn analog_capture_centers_only_lost_axes_and_requires_rearming() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, Preset::gamepad());
    install(&mut engine, routes(1), now);
    let left = Axis::LeftX;
    let right = Axis::RightY;
    let trigger = Axis::LeftTrigger;
    for a in [left, right, trigger] {
        axis(&mut engine, 1, a, 1., now);
    }
    assert_eq!(
        take(&mut engine).1,
        [
            OutputEvent::Axis(left, 1.),
            OutputEvent::Axis(right, 1.),
            OutputEvent::Axis(trigger, 1.)
        ]
    );
    let mut table = routes(2);
    let sidebar = owner(InputLayer::Sidebar, 1);
    table.set(sidebar, &[]).unwrap();
    install(&mut engine, table.clone(), now);
    assert!(take(&mut engine).1.is_empty());
    table.revision = 3;
    table
        .set(
            sidebar,
            &[InputRule::receive(
                InputMask::LEFT_STICK | InputMask::axis(trigger),
            )],
        )
        .unwrap();
    install(&mut engine, table.clone(), now);
    assert_eq!(
        take(&mut engine).1,
        [OutputEvent::Axis(left, 0.), OutputEvent::Axis(trigger, 0.)]
    );
    table.revision = 4;
    table.disable(sidebar).unwrap();
    install(&mut engine, table, now);
    take(&mut engine);
    for a in [left, trigger] {
        axis(&mut engine, 1, a, 0.9, now);
    }
    assert_eq!(take(&mut engine), (vec![], vec![]));
    for a in [left, trigger] {
        axis(&mut engine, 1, a, 0., now);
        axis(&mut engine, 1, a, 1., now);
    }
    assert_eq!(
        take(&mut engine).1,
        [OutputEvent::Axis(left, 1.), OutputEvent::Axis(trigger, 1.)]
    );
}

#[test]
fn keyboard_repeats_are_owned_and_old_characters_cannot_follow_a_new_lease() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, Preset::desktop());
    let mut table = routes(1);
    let keyboard = owner(InputLayer::Keyboard, 2);
    table
        .set(keyboard, &[InputRule::receive(InputMask::GAMEPAD)])
        .unwrap();
    install(&mut engine, table.clone(), now);
    let chord = |revision| InputCommand::RoutedKey {
        generation: 1,
        revision,
        key: Key::A,
        ctrl: false,
        alt: false,
        shift: false,
    };
    engine.configure(chord(1), now);
    assert_eq!(take(&mut engine).1, [key(Key::A, true), key(Key::A, false)]);
    for b in [Button::West, Button::Right] {
        button(&mut engine, 1, b, true, now);
    }
    take(&mut engine);
    engine.repeat_navigation(at(now, 361));
    let repeats = take(&mut engine).0;
    assert_eq!(repeats.len(), 2);
    assert!(repeats.iter().all(
        |e| matches!(e,InputEvent::Routed{owner,phase:InputPhase::Repeat,..} if *owner==keyboard)
    ));
    table.revision = 2;
    table
        .set(
            owner(InputLayer::Sidebar, 1),
            &[InputRule::receive(InputMask::ALL)],
        )
        .unwrap();
    install(&mut engine, table.clone(), now);
    assert_eq!(
        take(&mut engine)
            .0
            .iter()
            .filter(|ev| matches!(
                ev,
                InputEvent::Routed {
                    phase: InputPhase::Cancel,
                    ..
                }
            ))
            .count(),
        2
    );
    engine.repeat_navigation(at(now, 900));
    engine.configure(chord(1), now);
    engine.configure(chord(2), now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    table.revision = 3;
    table.disable(owner(InputLayer::Sidebar, 1)).unwrap();
    install(&mut engine, table, now);
    engine.configure(chord(1), now);
    assert!(take(&mut engine).1.is_empty());
}

#[test]
fn observation_stops_for_pad_capture_but_not_for_an_empty_banner() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    install(&mut engine, routes(1), now);
    let observation = Observation {
        device: 1,
        generation: 1,
    };
    engine.configure(
        InputCommand::StartObservation {
            generation: 1,
            observation,
        },
        now,
    );
    let mut table = routes(2);
    let sidebar = owner(InputLayer::Sidebar, 1);
    table.set(sidebar, &[]).unwrap();
    install(&mut engine, table.clone(), now);
    take(&mut engine);
    button(&mut engine, 1, Button::South, true, now);
    assert_eq!(
        take(&mut engine).0,
        [InputEvent::Observed {
            observation,
            sample: DeviceSample::Button {
                button: Button::South,
                pressed: true
            }
        }]
    );
    table.revision = 3;
    table
        .set(sidebar, &[InputRule::receive(InputMask::ALL)])
        .unwrap();
    install(&mut engine, table, now);
    take(&mut engine);
    button(&mut engine, 1, Button::South, false, now);
    engine.configure(
        InputCommand::StartObservation {
            generation: 1,
            observation,
        },
        now,
    );
    button(&mut engine, 1, Button::South, true, now);
    assert_eq!(
        take(&mut engine).0,
        [InputEvent::Routed {
            generation: 1,
            owner: sidebar,
            action: RoutedAction::Navigation(Navigation::Confirm),
            pressed_at: None,
            phase: InputPhase::Press,
        }]
    );
}

#[test]
fn a_staged_table_cannot_accept_motion_before_focus_and_recenter() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    engine.begin_focus(1);
    let mut table = routes(1);
    let keyboard = owner(InputLayer::Keyboard, 3);
    table
        .set(keyboard, &[InputRule::receive(InputMask::GAMEPAD)])
        .unwrap();
    install(&mut engine, table, now);
    take(&mut engine);
    axis(&mut engine, 1, Axis::LeftX, 1., now);
    engine.repeat_navigation(at(now, 361));
    assert_eq!(take(&mut engine), (vec![], vec![]));
    engine
        .confirm_focus(1, GAME, Preset::desktop(), None)
        .unwrap();
    take(&mut engine);
    axis(&mut engine, 1, Axis::LeftX, 0.9, now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    axis(&mut engine, 1, Axis::LeftX, 0., now);
    axis(&mut engine, 1, Axis::LeftX, 1., now);
    assert_eq!(
        take(&mut engine).0,
        [InputEvent::Routed {
            generation: 1,
            owner: keyboard,
            action: RoutedAction::Navigation(Navigation::Right),
            pressed_at: None,
            phase: InputPhase::Press,
        }]
    );
}

#[test]
fn mapped_capture_preserves_the_other_stick_and_never_replays_the_old_trigger() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, Preset::mapped_xbox());
    install(&mut engine, routes(1), now);
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(1);
    engine.set_mapped_active(true);
    let frame = |engine: &mut Engine, raw: i32| {
        let mut events = [Axis::LeftX, Axis::RightX, Axis::LeftTrigger]
            .map(|axis| PhysicalEvent::Axis {
                device: 1,
                axis,
                raw,
                normalized: if raw == 0 { 0. } else { 1. },
            })
            .to_vec();
        engine.mapped_frame(1, &mut events, now);
    };
    frame(&mut engine, 255);
    assert_eq!(take(&mut engine).1.len(), 3);
    let mut table = routes(2);
    let sidebar = owner(InputLayer::Sidebar, 3);
    table
        .set(
            sidebar,
            &[InputRule::receive(
                InputMask::LEFT_STICK | InputMask::axis(Axis::LeftTrigger),
            )],
        )
        .unwrap();
    install(&mut engine, table.clone(), now);
    assert_eq!(
        take(&mut engine).1,
        [
            OutputEvent::RawAxis(Axis::LeftX, 0),
            OutputEvent::RawAxis(Axis::LeftTrigger, 0)
        ]
    );
    table.revision = 3;
    table.disable(sidebar).unwrap();
    install(&mut engine, table, now);
    frame(&mut engine, 254);
    assert_eq!(
        take(&mut engine).1,
        [OutputEvent::RawAxis(Axis::RightX, 254)]
    );
    frame(&mut engine, 0);
    take(&mut engine);
    frame(&mut engine, 255);
    assert_eq!(take(&mut engine).1.len(), 3);
}

#[test]
fn routed_sidebar_options_carries_the_device_press_time_through_a_delayed_poll() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    let sidebar = owner(InputLayer::Sidebar, 1);
    let mut table = routes(1);
    table
        .set(sidebar, &[InputRule::receive(InputMask::ALL)])
        .unwrap();
    install(&mut engine, table, now);
    take(&mut engine);
    for pressed in [true, false] {
        engine.physical(
            PhysicalEvent::Timed {
                device: 1,
                at: at(now, 5),
                sample: DeviceSample::Button {
                    button: Button::West,
                    pressed,
                },
            },
            at(now, 125),
        );
        assert_eq!(
            take(&mut engine).0,
            [InputEvent::Routed {
                generation: 1,
                owner: sidebar,
                action: RoutedAction::Navigation(Navigation::Options),
                phase: if pressed {
                    InputPhase::Press
                } else {
                    InputPhase::Release
                },
                pressed_at: pressed.then_some(at(now, 5)),
            }]
        );
    }
}

#[test]
fn mapped_sidebar_snapshot_is_once_only_and_preserves_the_source_timestamp() {
    let now = Instant::now();
    let mut engine = Engine::default();
    let mut preset = Preset::mapped_xbox();
    preset.bindings.insert(
        Button::South,
        Binding::System {
            action: SystemAction::Sidebar,
        },
    );
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, preset);
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(11);
    engine.set_mapped_active(true);
    engine.configure(
        InputCommand::RecordSidebarBanner {
            changed_at: now,
            banner: SidebarBanner::None,
        },
        now,
    );
    take(&mut engine);
    let mut events = [true, true, false]
        .map(|pressed| PhysicalEvent::Timed {
            device: 1,
            at: at(now, 1),
            sample: DeviceSample::Button {
                button: Button::South,
                pressed,
            },
        })
        .to_vec();
    engine.mapped_frame(1, &mut events, at(now, 10));
    let events = take(&mut engine).0;
    let [InputEvent::SidebarGesture { press, .. }] = events.as_slice() else {
        panic!("expected exactly one mapped gesture, got {events:?}");
    };
    assert_eq!(
        press.source,
        SidebarSource::Mapping {
            device: 1,
            request: Some(11),
        }
    );
    assert_eq!(press.pressed_at, Some(at(now, 1)));
    assert_eq!(press.banner, SidebarBanner::None);
}

#[test]
fn capacity_never_evicts_an_active_contact_or_replays_an_overflow() {
    let now = Instant::now();
    let mut engine = Engine::default();
    focus(&mut engine, UI, Preset::desktop());
    install(&mut engine, routes(1), now);
    take(&mut engine);
    let send = |engine: &mut Engine, press, phase| {
        engine.configure(
            InputCommand::Contact {
                generation: 1,
                revision: 1,
                contact: Contact {
                    press,
                    device: 1,
                    kind: ContactKind::Touch(press),
                    bottom_group: None,
                    point: (0, 0),
                },
                phase,
            },
            now,
        );
    };
    for press in 1..=33 {
        send(&mut engine, press, InputPhase::Press);
    }
    assert_eq!(take(&mut engine).0.len(), 32);
    send(&mut engine, 1, InputPhase::Release);
    send(&mut engine, 33, InputPhase::Press);
    send(&mut engine, 33, InputPhase::Release);
    send(&mut engine, 34, InputPhase::Press);
    let events = take(&mut engine).0;
    assert_eq!(events.len(), 2);
    let expected = [(1, InputPhase::Release), (34, InputPhase::Press)];
    for (event, (id, edge)) in events.iter().zip(expected) {
        let InputEvent::Routed {
            action: RoutedAction::Contact(contact),
            phase,
            ..
        } = event
        else {
            panic!("unexpected contact event {event:?}");
        };
        assert_eq!((contact.press, *phase), (id, edge));
    }
}
