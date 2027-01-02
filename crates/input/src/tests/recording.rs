use super::*;

fn start(engine: &mut Engine, observation: Observation, now: Instant) {
    engine.configure(
        InputCommand::StartDirectionRecording {
            generation: engine.generation,
            observation,
        },
        now,
    );
}

fn fixture(now: Instant) -> (Engine, Observation) {
    let mut engine = gestures::handheld(now, UI, Preset::desktop());
    let observation = Observation {
        device: 1,
        generation: 1,
    };
    start(&mut engine, observation, now);
    assert!(take(&mut engine).0.is_empty());
    (engine, observation)
}

fn frame(engine: &mut Engine, samples: &[(Button, bool)], now: Instant) {
    engine.mapped_frame(
        1,
        &mut samples
            .iter()
            .map(|&(button, pressed)| PhysicalEvent::Button {
                device: 1,
                button,
                pressed,
            })
            .collect(),
        now,
    );
}

fn observed(observation: Observation, button: Button) -> InputEvent {
    InputEvent::Observed {
        observation,
        sample: DeviceSample::Button {
            button,
            pressed: true,
        },
    }
}

#[test]
fn same_report_diagonal_releases_rearm_the_next_recording_step() {
    let now = Instant::now();
    for released in [true, false] {
        let (mut engine, observation) = fixture(now);
        let mut samples = vec![
            (Button::Up, true),
            (Button::Right, true),
            (Button::Up, false),
        ];
        if released {
            samples.push((Button::Right, false));
        }
        frame(&mut engine, &samples, now);
        frame(
            &mut engine,
            &[(Button::Left, true), (Button::Left, false)],
            now,
        );
        if !released {
            assert_eq!(take(&mut engine), (vec![], vec![]));
            frame(&mut engine, &[(Button::Right, false)], now);
            frame(
                &mut engine,
                &[(Button::Left, true), (Button::Left, false)],
                now,
            );
        }
        assert_eq!(
            take(&mut engine),
            (vec![observed(observation, Button::Left)], vec![]),
            "released={released}"
        );
    }
}

#[test]
fn recording_accepts_only_the_verified_pair_xbox_with_a_live_ui_lease() {
    let now = Instant::now();
    for variant in 0..6 {
        let mut engine = gestures::handheld(now, UI, Preset::desktop());
        let mut observation = Observation {
            device: 1,
            generation: 1,
        };
        match variant {
            0 => observation.device = 2,
            1 => {
                attach(&mut engine, 3, vec![], [0.; 6], now);
                observation.device = 3;
            }
            2 => {
                engine.physical(PhysicalEvent::Disconnect { device: 2 }, now);
            }
            3 => focus(&mut engine, GAME, Preset::desktop()),
            4 => engine.configure(InputCommand::SetMainAwake(false), now),
            _ => observation.device = 999,
        }
        take(&mut engine);
        start(&mut engine, observation, now);
        assert_eq!(
            take(&mut engine),
            (vec![InputEvent::ObservationLost(observation)], vec![])
        );
    }
}

#[test]
fn recording_filters_axes_releases_repeats_and_non_recording_controls() {
    let now = Instant::now();
    let (mut engine, observation) = fixture(now);
    axis(&mut engine, 1, Axis::LeftX, 0.8, now);
    frame(
        &mut engine,
        &[(Button::West, true), (Button::West, false)],
        now,
    );
    frame(
        &mut engine,
        &[(Button::Up, true), (Button::Up, true), (Button::Up, false)],
        now,
    );
    frame(
        &mut engine,
        &[
            (Button::South, true),
            (Button::South, false),
            (Button::East, true),
            (Button::East, false),
        ],
        now,
    );
    button(&mut engine, 2, Button::South, true, now);
    assert_eq!(
        take(&mut engine),
        (
            vec![
                observed(observation, Button::Up),
                observed(observation, Button::South),
                observed(observation, Button::East)
            ],
            vec![]
        )
    );
}

#[test]
fn diagonal_waits_for_center_but_never_blocks_a_or_b_exit() {
    let now = Instant::now();
    for reverse in [true, false] {
        let (mut engine, observation) = fixture(now);
        let mut diagonal = [(Button::Up, true), (Button::Right, true)];
        if reverse {
            diagonal.reverse();
        }
        frame(&mut engine, &diagonal, now);
        frame(
            &mut engine,
            &[(Button::Up, false), (Button::Down, true)],
            now,
        );
        frame(
            &mut engine,
            &[
                (Button::South, true),
                (Button::South, false),
                (Button::East, true),
                (Button::East, false),
            ],
            now,
        );
        frame(
            &mut engine,
            &[(Button::Down, false), (Button::Right, false)],
            now,
        );
        frame(
            &mut engine,
            &[(Button::Left, true), (Button::Left, false)],
            now,
        );
        assert_eq!(
            take(&mut engine),
            (
                vec![
                    observed(observation, Button::South),
                    observed(observation, Button::East),
                    observed(observation, Button::Left)
                ],
                vec![]
            )
        );
    }
}

#[test]
fn equal_timestamp_complete_reports_roll_and_repeat_independently() {
    let now = Instant::now();
    let (mut engine, observation) = fixture(now);
    engine.physical(
        PhysicalEvent::ReportGroup(Some(DirectionReport {
            command_release: false,
            directions: 3,
        })),
        now,
    );
    frame(&mut engine, &[(Button::Up, true)], now);
    frame(&mut engine, &[(Button::Right, true)], now);
    frame(&mut engine, &[(Button::Up, false)], now);
    frame(&mut engine, &[(Button::Right, false)], now);
    frame(&mut engine, &[(Button::Up, true), (Button::Up, false)], now);
    frame(&mut engine, &[(Button::Up, true), (Button::Up, false)], now);
    engine.physical(PhysicalEvent::ReportGroup(None), now);
    assert_eq!(
        take(&mut engine),
        (
            vec![
                observed(observation, Button::Up),
                observed(observation, Button::Right),
                observed(observation, Button::Up),
                observed(observation, Button::Up)
            ],
            vec![]
        )
    );
}

#[test]
fn start_and_stop_fence_held_controls_without_affecting_another_controller() {
    let now = Instant::now();
    let mut engine = gestures::handheld(now, UI, Preset::desktop());
    button(&mut engine, 1, Button::Up, true, now);
    take(&mut engine);
    let observation = Observation {
        device: 1,
        generation: 1,
    };
    start(&mut engine, observation, now);
    take(&mut engine);
    frame(
        &mut engine,
        &[
            (Button::Right, true),
            (Button::Right, false),
            (Button::Up, false),
        ],
        now,
    );
    assert!(take(&mut engine).0.is_empty());
    frame(&mut engine, &[(Button::Up, true)], now);
    assert_eq!(take(&mut engine).0, vec![observed(observation, Button::Up)]);
    attach(&mut engine, 3, vec![], [0.; 6], now);
    take(&mut engine);
    button(&mut engine, 3, Button::South, true, now);
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::Navigate {
            action: Navigation::Confirm,
            pressed: true,
            ..
        }]
    ));
    engine.configure(InputCommand::StopObservation(observation), now);
    frame(&mut engine, &[(Button::Up, true), (Button::Up, false)], now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    frame(&mut engine, &[(Button::Up, true), (Button::Up, false)], now);
    assert_eq!(take(&mut engine).0.len(), 2);
}

#[test]
fn loss_paths_retire_recording_and_drop_unsent_steps() {
    let now = Instant::now();
    for variant in 0..7 {
        let (mut engine, observation) = fixture(now);
        frame(&mut engine, &[(Button::Up, true)], now);
        match variant {
            0 => {
                engine.begin_focus(engine.generation + 1);
            }
            1 => engine.configure(InputCommand::SetMainAwake(false), now),
            2 => engine.physical(PhysicalEvent::Disconnect { device: 2 }, now),
            3 => engine.physical(
                PhysicalEvent::Resynchronized {
                    device: 1,
                    held: vec![Button::Up],
                    axes: [0.; 6],
                },
                now,
            ),
            4 => {
                attach_at(
                    &mut engine,
                    4,
                    "inputplumber:keyboard",
                    vec![],
                    [0.; 6],
                    now,
                );
            }
            5 => {
                engine.keyboard_capture(engine.generation, 4);
            }
            _ => {
                let mut routes = InputRoutes::new(1);
                routes
                    .set(
                        InputOwner {
                            layer: InputLayer::Keyboard,
                            instance: 2,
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
            }
        }
        let events = take(&mut engine).0;
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == InputEvent::ObservationLost(observation))
                .count(),
            1,
            "variant={variant}: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, InputEvent::Observed { .. })),
            "{events:?}"
        );
        frame(
            &mut engine,
            &[(Button::Right, true), (Button::Right, false)],
            now,
        );
        assert!(!take(&mut engine)
            .0
            .iter()
            .any(|e| matches!(e, InputEvent::Observed { .. })));
    }
}

#[test]
fn reserved_chassis_keys_cancel_recording_and_keep_their_system_route() {
    let now = Instant::now();
    let (mut engine, observation) = fixture(now);
    frame(&mut engine, &[(Button::Up, true)], now);
    button(&mut engine, 2, Button::Home, true, now);
    assert_eq!(
        take(&mut engine).0,
        vec![InputEvent::ObservationLost(observation)]
    );
    engine.tick_timeouts(now + Duration::from_millis(401));
    assert!(take(&mut engine)
        .0
        .iter()
        .any(|e| matches!(e, InputEvent::Home { .. })));
}

#[test]
fn ordinary_sampling_still_reports_raw_axes_and_both_edges_and_stale_stop_is_ignored() {
    let now = Instant::now();
    let (mut engine, first) = fixture(now);
    let second = Observation {
        generation: 2,
        ..first
    };
    engine.configure(
        InputCommand::StartObservation {
            generation: engine.generation,
            observation: second,
        },
        now,
    );
    take(&mut engine);
    engine.configure(InputCommand::StopObservation(first), now);
    start(&mut engine, first, now);
    axis(&mut engine, 1, Axis::LeftX, 0.8, now);
    frame(
        &mut engine,
        &[
            (Button::Up, true),
            (Button::Right, true),
            (Button::Up, false),
            (Button::Right, false),
        ],
        now,
    );
    let events = take(&mut engine).0;
    assert_eq!(events.len(), 5);
    assert!(events
        .iter()
        .all(|e| matches!(e, InputEvent::Observed { observation, .. } if *observation == second)));
    assert!(matches!(
        events[0],
        InputEvent::Observed {
            sample: DeviceSample::Axis { .. },
            ..
        }
    ));
}
