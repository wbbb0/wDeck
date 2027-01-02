use super::*;

fn table() -> Box<DirectionTable> {
    Box::new(DirectionTable {
        entries: vec![
            DirectionEntry {
                sequence: vec![Button::Up, Button::Right, Button::Down],
                keyboard: false,
            },
            DirectionEntry {
                sequence: vec![Button::Up, Button::Right, Button::Left],
                keyboard: false,
            },
            DirectionEntry {
                sequence: vec![Button::Up, Button::Left, Button::Up],
                keyboard: true,
            },
        ],
    })
}

fn setup(target: Target, preset: Preset, now: Instant) -> Engine {
    let mut engine = gestures::handheld(now, target, preset);
    engine.keys = SystemKeys::Odin3;
    engine.configure(
        InputCommand::SetDirections {
            generation: engine.generation,
            version: 1,
            table: Some(table()),
        },
        now,
    );
    take(&mut engine);
    engine
}

fn command(engine: &mut Engine, pressed: bool, now: Instant) {
    button(engine, 2, Button::BackRight, pressed, now);
}

fn tap(engine: &mut Engine, key: Button, now: Instant) {
    button(engine, 1, key, true, now);
    button(engine, 1, key, false, now);
}

fn terminals(events: &[InputEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, InputEvent::DirectionComplete { .. }))
        .count()
}

#[test]
fn same_report_diagonal_releases_rearm_runtime_instructions() {
    let now = Instant::now();
    for released in [true, false] {
        let mut engine = setup(UI, Preset::desktop(), now);
        command(&mut engine, true, now);
        let mut samples = vec![
            (Button::Up, true),
            (Button::Right, true),
            (Button::Up, false),
        ];
        if released {
            samples.push((Button::Right, false));
        }
        engine.mapped_frame(
            1,
            &mut samples
                .into_iter()
                .map(|(button, pressed)| PhysicalEvent::Button {
                    device: 1,
                    button,
                    pressed,
                })
                .collect(),
            now,
        );
        if !released {
            for key in [Button::Up, Button::Down, Button::Left] {
                tap(&mut engine, key, now);
            }
            let events = take(&mut engine).0;
            assert_eq!(terminals(&events), 0);
            assert!(!events.iter().any(|event| matches!(
                event,
                InputEvent::DirectionProgress { entered: 1.., .. }
                    | InputEvent::DirectionProgress { error: true, .. }
            )));
            button(&mut engine, 1, Button::Right, false, now);
        }
        for key in [Button::Up, Button::Right, Button::Down] {
            tap(&mut engine, key, now);
        }
        assert_eq!(terminals(&take(&mut engine).0), 1, "released={released}");
    }
}

#[test]
fn direction_table_exposes_and_checks_shared_limits() {
    assert_eq!(DirectionTable::LIMIT, 8);
    assert_eq!(DirectionTable::STEPS, 2..=6);
    for length in [
        *DirectionTable::STEPS.start() - 1,
        *DirectionTable::STEPS.start(),
        *DirectionTable::STEPS.end(),
        *DirectionTable::STEPS.end() + 1,
    ] {
        let table = DirectionTable {
            entries: vec![DirectionEntry {
                sequence: vec![Button::Up; length],
                keyboard: false,
            }],
        };
        assert_eq!(
            table.validate().is_ok(),
            DirectionTable::STEPS.contains(&length)
        );
    }
    let directions = [Button::Up, Button::Right, Button::Down, Button::Left];
    let mut table = DirectionTable {
        entries: (0..DirectionTable::LIMIT)
            .map(|i| DirectionEntry {
                sequence: vec![
                    directions[i / directions.len()],
                    directions[i % directions.len()],
                ],
                keyboard: false,
            })
            .collect(),
    };
    assert!(table.validate().is_ok());
    table.entries.push(DirectionEntry {
        sequence: vec![Button::Down, Button::Up],
        keyboard: false,
    });
    assert!(table.validate().is_err());
}

#[test]
fn direction_table_and_conflicts_are_explicit_and_bounded() {
    assert!(table().validate().is_ok());
    for sequence in [
        vec![Button::Up],
        vec![Button::Up; 7],
        vec![Button::South, Button::Up],
    ] {
        assert!(DirectionTable {
            entries: vec![DirectionEntry {
                sequence,
                keyboard: false
            }]
        }
        .validate()
        .is_err());
    }
    let mut duplicate = table();
    duplicate.entries.push(duplicate.entries[0].clone());
    assert!(duplicate.validate().is_err());
    duplicate.entries.pop();
    duplicate.entries[0].sequence.pop();
    assert!(duplicate.validate().is_err());
    let mut many = table();
    many.entries.resize(9, many.entries[0].clone());
    assert!(many.validate().is_err());
    for layer in [false, true] {
        let mut preset = Preset::desktop();
        assert!(!preset.direction_conflict());
        if layer {
            &mut preset.fn_bindings
        } else {
            &mut preset.bindings
        }
        .insert(Button::BackRight, Binding::Disabled);
        assert!(preset.direction_conflict());
    }
    for key in [
        Button::BackRight,
        Button::Up,
        Button::Right,
        Button::Down,
        Button::Left,
    ] {
        let mut preset = Preset::desktop();
        preset.fn_button = Some(key);
        assert!(preset.direction_conflict());
    }
    assert_eq!(SystemKeys::Generic.direction_button(), None);
    assert_eq!(
        SystemKeys::PocketDs.direction_button(),
        Some(Button::BackRight)
    );
}

#[test]
fn directions_complete_once_before_hide_without_waiting_for_hud() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    command(&mut engine, true, now);
    tap(&mut engine, Button::Up, now);
    let (events, output) = take(&mut engine);
    assert!(output.is_empty());
    assert!(matches!(
        events.as_slice(),
        [InputEvent::DirectionProgress {
            entered: 1,
            candidates: 7,
            visible: true,
            ..
        }]
    ));
    tap(&mut engine, Button::Right, now);
    tap(&mut engine, Button::Down, now);
    let (events, output) = take(&mut engine);
    assert!(output.is_empty());
    let [InputEvent::DirectionComplete {
        token,
        entry: 0,
        keyboard: false,
    }, InputEvent::DirectionProgress { visible: false, .. }] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    let token = token.clone();
    assert!(token.current());
    for _ in 0..3 {
        tap(&mut engine, Button::Up, now);
    }
    assert!(take(&mut engine).0.is_empty());
    command(&mut engine, false, now);
    assert!(
        token.current(),
        "release cannot retract a completed instruction"
    );
    focus(&mut engine, UI, Preset::desktop());
    assert!(!token.current());
}

#[test]
fn wrong_step_resets_without_reusing_the_wrong_first_step() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    command(&mut engine, true, now);
    tap(&mut engine, Button::Up, now);
    tap(&mut engine, Button::Up, now);
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::DirectionProgress {
            entered: 0,
            error: true,
            candidates: 7,
            ..
        }]
    ));
    tap(&mut engine, Button::Right, now);
    tap(&mut engine, Button::Down, now);
    assert_eq!(terminals(&take(&mut engine).0), 0);
    for key in [Button::Up, Button::Right, Button::Down] {
        tap(&mut engine, key, now);
    }
    assert_eq!(terminals(&take(&mut engine).0), 1);
}

#[test]
fn preheld_direction_keeps_its_release_and_waits_for_center() {
    let now = Instant::now();
    let mut engine = setup(GAME, Preset::desktop(), now);
    button(&mut engine, 1, Button::Up, true, now);
    assert!(!take(&mut engine).1.is_empty());
    command(&mut engine, true, now);
    tap(&mut engine, Button::Right, now);
    assert_eq!(terminals(&take(&mut engine).0), 0);
    button(&mut engine, 1, Button::Up, false, now);
    assert_eq!(take(&mut engine).1, vec![key(Key::Up, false)]);
    for key in [Button::Up, Button::Right, Button::Down] {
        tap(&mut engine, key, now);
    }
    assert_eq!(terminals(&take(&mut engine).0), 1);
}

#[test]
fn fn_and_command_first_press_wins_and_same_report_fn_wins() {
    let now = Instant::now();
    for fn_first in [true, false] {
        let mut engine = setup(UI, Preset::desktop(), now);
        if fn_first {
            button(&mut engine, 2, Button::BackLeft, true, now);
        }
        command(&mut engine, true, now);
        if !fn_first {
            button(&mut engine, 2, Button::BackLeft, true, now);
        }
        for key in [Button::Up, Button::Right, Button::Down] {
            tap(&mut engine, key, now);
        }
        assert_eq!(terminals(&take(&mut engine).0), usize::from(!fn_first));
    }
    let mut engine = setup(UI, Preset::desktop(), now);
    engine.mapped_frame(
        2,
        &mut vec![
            PhysicalEvent::Button {
                device: 2,
                button: Button::BackRight,
                pressed: true,
            },
            PhysicalEvent::Button {
                device: 2,
                button: Button::BackLeft,
                pressed: true,
            },
        ],
        now,
    );
    assert!(!take(&mut engine)
        .0
        .iter()
        .any(|e| matches!(e, InputEvent::DirectionProgress { visible: true, .. })));
}

#[test]
fn complete_report_diagonal_and_modifier_release_are_not_steps() {
    let now = Instant::now();
    for reverse in [false, true] {
        let mut engine = setup(UI, Preset::desktop(), now);
        command(&mut engine, true, now);
        let mut events = vec![
            PhysicalEvent::Button {
                device: 1,
                button: Button::Up,
                pressed: true,
            },
            PhysicalEvent::Button {
                device: 1,
                button: Button::Right,
                pressed: true,
            },
        ];
        if reverse {
            events.reverse();
        }
        engine.mapped_frame(1, &mut events, now);
        button(&mut engine, 1, Button::Up, false, now);
        button(&mut engine, 1, Button::Right, false, now);
        assert_eq!(terminals(&take(&mut engine).0), 0);
        for key in [Button::Up, Button::Right] {
            tap(&mut engine, key, now);
        }
        engine.physical(
            PhysicalEvent::ReportGroup(Some(DirectionReport {
                command_release: true,
                directions: 1 << 2,
            })),
            now,
        );
        if reverse {
            command(&mut engine, false, now);
        }
        button(&mut engine, 1, Button::Down, true, now);
        if !reverse {
            command(&mut engine, false, now);
        }
        engine.physical(PhysicalEvent::ReportGroup(None), now);
        assert_eq!(terminals(&take(&mut engine).0), 0);
    }
}

#[test]
fn same_group_entry_tap_and_new_direction_never_leak_to_the_target() {
    let now = Instant::now();
    for target in [UI, GAME] {
        let mut engine = setup(target, Preset::desktop(), now);
        engine.physical(
            PhysicalEvent::ReportGroup(Some(DirectionReport {
                command_release: true,
                directions: 1,
            })),
            now,
        );
        engine.mapped_frame(
            2,
            &mut vec![
                PhysicalEvent::Button {
                    device: 2,
                    button: Button::BackRight,
                    pressed: true,
                },
                PhysicalEvent::Button {
                    device: 2,
                    button: Button::BackRight,
                    pressed: false,
                },
            ],
            now,
        );
        engine.mapped_frame(
            1,
            &mut vec![PhysicalEvent::Button {
                device: 1,
                button: Button::Up,
                pressed: true,
            }],
            now,
        );
        engine.physical(PhysicalEvent::ReportGroup(None), now);
        let (events, output) = take(&mut engine);
        assert!(
            output.is_empty(),
            "same-group command release leaked game input: {output:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                InputEvent::Navigate { .. }
                    | InputEvent::Routed { .. }
                    | InputEvent::DirectionComplete { .. }
            )),
            "{events:?}"
        );
        button(&mut engine, 1, Button::Up, false, now);
        assert_eq!(take(&mut engine), (vec![], vec![]));
        tap(&mut engine, Button::Up, now);
        let (events, output) = take(&mut engine);
        assert!(
            !events.is_empty() || !output.is_empty(),
            "a fresh press after release must rearm"
        );
    }
}

#[test]
fn equal_stamp_independent_modifier_reports_keep_the_first_press_owner() {
    let now = Instant::now();
    for fn_first in [true, false] {
        let mut engine = setup(UI, Preset::desktop(), now);
        engine.physical(
            PhysicalEvent::ReportGroup(Some(DirectionReport::default())),
            now,
        );
        for button in if fn_first {
            [Button::BackLeft, Button::BackRight]
        } else {
            [Button::BackRight, Button::BackLeft]
        } {
            engine.mapped_frame(
                2,
                &mut vec![PhysicalEvent::Button {
                    device: 2,
                    button,
                    pressed: true,
                }],
                now,
            );
        }
        engine.physical(PhysicalEvent::ReportGroup(None), now);
        for button in [Button::Up, Button::Right, Button::Down] {
            tap(&mut engine, button, now);
        }
        assert_eq!(terminals(&take(&mut engine).0), usize::from(!fn_first));
    }
}

#[test]
fn analog_fn_uses_the_configured_press_threshold_for_group_priority() {
    let now = Instant::now();
    for normalized in [0.1, 0.9] {
        let mut preset = Preset::desktop();
        preset.fn_button = Some(Button::LeftTrigger);
        preset.triggers.press = 0.8;
        let mut engine = setup(GAME, preset, now);
        axis(&mut engine, 1, Axis::LeftTrigger, normalized, now);
        command(&mut engine, true, now);
        assert_eq!(
            take(&mut engine)
                .0
                .iter()
                .any(|e| matches!(e, InputEvent::DirectionProgress { visible: true, .. })),
            normalized < 0.8
        );
    }
}

#[test]
fn completed_authority_retires_on_owner_change_even_after_entry_release() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    command(&mut engine, true, now);
    for key in [Button::Up, Button::Right, Button::Down] {
        tap(&mut engine, key, now);
    }
    let InputEvent::DirectionComplete { token, .. } = take(&mut engine).0.remove(0) else {
        unreachable!()
    };
    command(&mut engine, false, now);
    assert!(token.current());
    let mut routes = InputRoutes::new(1);
    routes
        .set(
            InputOwner {
                layer: InputLayer::Foreground,
                instance: 11,
            },
            &[InputRule::receive(InputMask::ALL)],
        )
        .unwrap();
    engine.configure(
        InputCommand::SetRoutes {
            generation: engine.generation,
            routes: Box::new(routes),
        },
        now,
    );
    assert!(!token.current());
}

#[test]
fn completed_direction_cannot_borrow_reconnected_nodes() {
    for device in [1, 2] {
        let now = Instant::now();
        let mut engine = setup(UI, Preset::desktop(), now);
        command(&mut engine, true, now);
        for key in [Button::Up, Button::Right, Button::Down] {
            tap(&mut engine, key, now);
        }
        let InputEvent::DirectionComplete { token, .. } = take(&mut engine).0.remove(0) else {
            unreachable!()
        };
        assert!(token.current());
        gestures::reconnect(&mut engine, device, now);
        assert!(!token.current());
    }
}

#[test]
fn source_replacement_cancels_and_cannot_complete_the_old_prefix() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    command(&mut engine, true, now);
    tap(&mut engine, Button::Up, now);
    let events = take(&mut engine).0;
    let InputEvent::DirectionProgress { token, .. } = &events[0] else {
        unreachable!()
    };
    attach_at(&mut engine, 3, "inputplumber:xb360", vec![], [0.; 6], now);
    assert!(!token.current());
    for key in [Button::Right, Button::Down] {
        tap(&mut engine, key, now);
    }
    assert_eq!(terminals(&take(&mut engine).0), 0);
}

#[test]
fn table_change_cancels_but_same_owner_refresh_does_not() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    let mut routes = InputRoutes::new(1);
    routes
        .set(
            InputOwner {
                layer: InputLayer::Foreground,
                instance: 4,
            },
            &[InputRule::receive(InputMask::ALL)],
        )
        .unwrap();
    engine.configure(
        InputCommand::SetRoutes {
            generation: engine.generation,
            routes: Box::new(routes.clone()),
        },
        now,
    );
    command(&mut engine, true, now);
    tap(&mut engine, Button::Up, now);
    routes.revision = 2;
    engine.configure(
        InputCommand::SetRoutes {
            generation: engine.generation,
            routes: Box::new(routes),
        },
        now,
    );
    tap(&mut engine, Button::Right, now);
    tap(&mut engine, Button::Down, now);
    assert_eq!(terminals(&take(&mut engine).0), 1);
    command(&mut engine, false, now);
    command(&mut engine, true, now);
    tap(&mut engine, Button::Up, now);
    engine.configure(
        InputCommand::SetDirections {
            generation: engine.generation,
            version: 2,
            table: Some(table()),
        },
        now,
    );
    for key in [Button::Up, Button::Right, Button::Down] {
        tap(&mut engine, key, now);
    }
    assert_eq!(terminals(&take(&mut engine).0), 0);
    command(&mut engine, false, now);
    command(&mut engine, true, now);
    for key in [Button::Up, Button::Right, Button::Down] {
        tap(&mut engine, key, now);
    }
    assert_eq!(terminals(&take(&mut engine).0), 1);
}

#[test]
fn keyboard_completion_has_one_handshake_and_original_token_rejection() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    command(&mut engine, true, now);
    for key in [Button::Up, Button::Left, Button::Up] {
        tap(&mut engine, key, now);
    }
    let events = take(&mut engine).0;
    assert_eq!(terminals(&events), 1);
    assert!(!events.iter().any(|e| matches!(
        e,
        InputEvent::System { .. } | InputEvent::MappedSystem { .. }
    )));
    let InputEvent::DirectionComplete {
        token,
        keyboard: true,
        ..
    } = &events[0]
    else {
        panic!("{events:?}")
    };
    let token = token.clone();
    assert!(engine.direction_current(&token, true));
    engine.configure(
        InputCommand::CancelDirectionKeyboard {
            token: token.clone(),
        },
        now,
    );
    assert!(!engine.direction_current(&token, true));
    assert!(engine.keyboard_capture(engine.generation, 5));
    engine.configure(InputCommand::CancelDirectionKeyboard { token }, now);
    assert!(
        engine.keyboard_captured(),
        "old rejection cannot revoke newer capture"
    );
}

#[test]
fn accepted_keyboard_capture_retires_the_completed_direction_authority() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    command(&mut engine, true, now);
    for button in [Button::Up, Button::Left, Button::Up] {
        tap(&mut engine, button, now);
    }
    let InputEvent::DirectionComplete {
        token,
        keyboard: true,
        ..
    } = take(&mut engine).0.remove(0)
    else {
        unreachable!()
    };
    assert!(token.current());
    assert!(engine.keyboard_capture(engine.generation, 5));
    assert!(!token.current());
    engine.configure(InputCommand::CancelDirectionKeyboard { token }, now);
    assert!(engine.keyboard_captured());
}

#[test]
fn keyboard_completion_fences_prior_keyboard_and_ui_holds_before_routes_arrive() {
    let now = Instant::now();
    for target in [GAME, UI] {
        let mut engine = setup(target, Preset::desktop(), now);
        button(&mut engine, 1, Button::South, true, now);
        take(&mut engine);
        command(&mut engine, true, now);
        for key in [Button::Up, Button::Left, Button::Up] {
            tap(&mut engine, key, now);
        }
        let (events, output) = take(&mut engine);
        assert_eq!(terminals(&events), 1);
        if target == GAME {
            assert_eq!(output, vec![key(Key::Enter, false)]);
        } else {
            assert!(events.iter().any(|e| matches!(
                e,
                InputEvent::Navigate {
                    action: Navigation::Confirm,
                    pressed: false,
                    ..
                }
            )));
        }
        let InputEvent::DirectionComplete { token, .. } = events
            .iter()
            .find(|e| matches!(e, InputEvent::DirectionComplete { .. }))
            .unwrap()
        else {
            unreachable!()
        };
        assert!(engine.direction_current(token, true));
        engine.configure(InputCommand::SetMainAwake(false), now);
        assert!(!token.current());
        engine.configure(InputCommand::SetMainAwake(true), now);
        assert!(!engine.direction_current(token, true));
    }
}

#[test]
fn same_owner_disable_or_reserved_key_keeps_chord_until_release() {
    let now = Instant::now();
    for reserved in [true, false] {
        let mut engine = setup(GAME, Preset::desktop(), now);
        button(&mut engine, 1, Button::Up, true, now);
        take(&mut engine);
        command(&mut engine, true, now);
        if reserved {
            button(&mut engine, 2, Button::Home, true, now);
        } else {
            engine.configure(
                InputCommand::SetDirections {
                    generation: engine.generation,
                    version: 2,
                    table: None,
                },
                now,
            );
        }
        button(&mut engine, 1, Button::Up, false, now);
        assert_eq!(take(&mut engine).1, vec![key(Key::Up, false)]);
        for key in [Button::Up, Button::Right, Button::Down] {
            tap(&mut engine, key, now);
        }
        assert!(take(&mut engine).1.is_empty());
        command(&mut engine, false, now);
        tap(&mut engine, Button::Up, now);
        assert_eq!(
            take(&mut engine).1,
            vec![key(Key::Up, true), key(Key::Up, false)]
        );
    }
}

#[test]
fn generic_external_observation_and_partial_source_routes_cannot_start() {
    let now = Instant::now();
    for variant in 0..4 {
        let mut engine = setup(UI, Preset::desktop(), now);
        match variant {
            0 => engine.keys = SystemKeys::Generic,
            1 => {
                attach(&mut engine, 3, vec![], [0.; 6], now);
            }
            2 => engine.configure(InputCommand::ObserveDevice(Some(1)), now),
            _ => {
                let mut routes = InputRoutes::new(1);
                routes
                    .set(
                        InputOwner {
                            layer: InputLayer::Foreground,
                            instance: 1,
                        },
                        &[InputRule::receive(InputMask::ALL)],
                    )
                    .unwrap();
                routes
                    .set(
                        InputOwner {
                            layer: InputLayer::Sidebar,
                            instance: 2,
                        },
                        &[InputRule::receive(InputMask::button(Button::Down))],
                    )
                    .unwrap();
                engine.configure(
                    InputCommand::SetRoutes {
                        generation: engine.generation,
                        routes: Box::new(routes),
                    },
                    now,
                );
            }
        }
        button(
            &mut engine,
            if variant == 1 { 3 } else { 2 },
            Button::BackRight,
            true,
            now,
        );
        assert!(!take(&mut engine)
            .0
            .iter()
            .any(|e| matches!(e, InputEvent::DirectionProgress { visible: true, .. })));
    }
}

#[test]
fn empty_table_consumes_and_none_releases_the_entry() {
    let now = Instant::now();
    let mut engine = setup(UI, Preset::desktop(), now);
    engine.configure(
        InputCommand::SetDirections {
            generation: engine.generation,
            version: 2,
            table: Some(Box::default()),
        },
        now,
    );
    command(&mut engine, true, now);
    tap(&mut engine, Button::Up, now);
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::DirectionProgress {
            candidates: 0,
            visible: true,
            ..
        }]
    ));
    command(&mut engine, false, now);
    engine.configure(
        InputCommand::SetDirections {
            generation: engine.generation,
            version: 3,
            table: None,
        },
        now,
    );
    take(&mut engine);
    command(&mut engine, true, now);
    tap(&mut engine, Button::Up, now);
    assert!(take(&mut engine).0.iter().any(|e| matches!(
        e,
        InputEvent::Navigate {
            action: Navigation::Up,
            pressed: true,
            ..
        }
    )));
}
