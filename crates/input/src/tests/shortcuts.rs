use super::*;

const TOGGLE: Binding = Binding::System {
    action: SystemAction::ToggleKeyboard,
};

#[test]
fn ui_projection_keeps_only_enabled_fn_shortcuts_and_preserves_navigation() {
    let mut source = Preset::mapped_xbox();
    source.fn_button = Some(Button::Select);
    source.bindings.insert(Button::South, TOGGLE);
    source.fn_bindings = [
        (Button::Up, TOGGLE),
        (
            Button::Down,
            Binding::SwitchApplication {
                id: "monitor.desktop".into(),
            },
        ),
        (Button::South, Binding::Disabled),
        (
            Button::East,
            Binding::GamepadButton {
                button: Button::South,
            },
        ),
        (Button::West, Binding::Key { key: Key::Tab }),
        (Button::Home, TOGGLE),
    ]
    .into();
    let mut expected = Preset::desktop();
    expected.fn_bindings = [
        (Button::Up, TOGGLE),
        (
            Button::Down,
            Binding::SwitchApplication {
                id: "monitor.desktop".into(),
            },
        ),
    ]
    .into();
    assert_eq!(source.clone().into_ui_shortcuts(), expected);
    source.fn_button = None;
    assert_eq!(source.into_ui_shortcuts(), Preset::desktop());
}

#[test]
fn ui_uses_the_current_shortcut_for_both_open_and_close() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    let mut preset = Preset::desktop();
    preset.fn_bindings = [(Button::East, TOGGLE)].into();
    focus(&mut engine, UI, preset);
    take(&mut engine);
    for token in [0, 1] {
        assert!(engine.keyboard_capture(1, token));
        button(&mut engine, 1, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::Up, true, now);
        button(&mut engine, 1, Button::Up, false, now);
        let navigation = take(&mut engine).0;
        assert!(matches!(
            navigation[0],
            InputEvent::Navigate {
                action: Navigation::Up,
                ..
            } | InputEvent::KeyboardPad {
                action: Navigation::Up,
                ..
            }
        ));
        button(&mut engine, 1, Button::East, true, now);
        button(&mut engine, 1, Button::East, false, now);
        button(&mut engine, 1, Button::BackLeft, false, now);
        assert_eq!(
            take(&mut engine).0,
            [InputEvent::System {
                generation: 1,
                action: SystemAction::ToggleKeyboard
            }]
        );
    }
}

#[test]
fn legacy_gamepad_accepts_a_moved_keyboard_shortcut() {
    let mut preset = Preset::gamepad();
    preset.fn_bindings = [(Button::East, TOGGLE)].into();
    preset.validate().unwrap();
    for &button in Button::ALL {
        for binding in [TOGGLE, Binding::Disabled, application(":steam")] {
            preset.fn_bindings = [(button, binding)].into();
            assert_eq!(preset.validate().is_ok(), button.shortcut_key());
        }
    }
    for forbidden in [
        Binding::System {
            action: SystemAction::Previous,
        },
        Binding::Key { key: Key::A },
        Binding::GamepadButton {
            button: Button::South,
        },
    ] {
        preset.fn_bindings = [(Button::Down, forbidden)].into();
        assert!(preset.validate().is_err());
    }
}

fn application(id: &str) -> Binding {
    Binding::SwitchApplication { id: id.into() }
}

const SWITCH: SystemAction = SystemAction::SwitchApplication {
    version: 18,
    index: 0,
};

pub(super) fn with_shortcuts(mut preset: Preset) -> Preset {
    assert!(preset.fn_bindings.is_empty());
    preset.fn_bindings = [
        (Button::Down, application("monitor.desktop")),
        (Button::East, TOGGLE),
    ]
    .into();
    assert_eq!(
        preset.compile_applications(18).unwrap(),
        ["monitor.desktop"]
    );
    preset.validate().unwrap();
    preset
}

#[test]
fn compile_deduplicates_all_sources_and_never_serializes_a_table_reference() {
    let mut preset = Preset::mapped_xbox();
    preset.bindings.insert(Button::South, application(":steam"));
    preset
        .fn_bindings
        .insert(Button::West, application("nested-editor.desktop"));
    preset.left_stick = StickConfig::for_mode(StickMode::Directions);
    preset.stick_directions[0][0] = application(":steam");
    preset.fn_stick_directions[0] = Some(preset.stick_directions[0].clone());
    preset.fn_stick_directions[0].as_mut().unwrap()[3] = application("nested-editor.desktop");
    preset.fn_stick_direction_inherit[0][0] = true;
    let json = serde_json::to_string(&preset).unwrap();
    assert_eq!(serde_json::from_str::<Preset>(&json).unwrap(), preset);
    assert_eq!(
        preset.compile_applications(18).unwrap(),
        [":steam", "nested-editor.desktop"]
    );
    let first = Binding::System { action: SWITCH };
    let second = Binding::System {
        action: SystemAction::SwitchApplication {
            version: 18,
            index: 1,
        },
    };
    assert_eq!(preset.binding(Button::South), first);
    assert_eq!(preset.binding_for_layer(Button::West, true), second);
    assert_eq!(preset.directions_for_layer(0, false)[0], first);
    assert_eq!(preset.directions_for_layer(0, true)[0], first);
    assert_eq!(preset.directions_for_layer(0, true)[3], second);
    preset.validate().unwrap();
    assert!(serde_json::to_string(&preset).is_err());
    assert!(serde_json::to_string(&SWITCH).is_err());
    assert!(serde_json::from_str::<Binding>(
        r#"{"kind":"system","action":{"switch_application":{"version":18,"index":0}}}"#
    )
    .is_err());
    let snapshot = preset.clone();
    assert!(preset.compile_applications(19).is_err());
    assert_eq!(preset, snapshot);
}

#[test]
fn failed_compilation_is_atomic_and_uncompiled_bindings_cannot_run() {
    assert!(valid_application_id(&"界".repeat(80)));
    for invalid in ["", "bad\nid", "dir/file.desktop", &"界".repeat(81)] {
        let mut preset = Preset::desktop();
        preset.bindings.insert(Button::East, application(":steam"));
        preset
            .fn_bindings
            .insert(Button::Down, application(invalid));
        let snapshot = preset.clone();
        assert!(preset.compile_applications(18).is_err());
        assert_eq!(preset, snapshot);
    }
    let now = Instant::now();
    for (target, mut preset) in [
        (UI, Preset::desktop()),
        (GAME, Preset::desktop()),
        (GAME, Preset::gamepad()),
        (GAME, Preset::mapped_xbox()),
    ] {
        preset
            .fn_bindings
            .insert(Button::Down, application(":steam"));
        let mut engine = gestures::handheld(now, target, preset);
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.request = Some(8);
        engine.set_mapped_active(true);
        button(&mut engine, 2, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::Down, true, now);
        assert_eq!(take(&mut engine), (vec![], vec![]));
    }
}

#[test]
fn switch_is_a_fresh_press_and_cannot_bounce_after_handoff() {
    let now = Instant::now();
    for (target, base) in [
        (UI, Preset::desktop()),
        (GAME, Preset::desktop()),
        (GAME, Preset::gamepad()),
        (GAME, Preset::mapped_xbox()),
    ] {
        let mut engine = gestures::handheld(now, target, with_shortcuts(base));
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.request = Some(8);
        engine.set_mapped_active(true);
        button(&mut engine, 1, Button::Down, true, now);
        let (edges, outputs) = take(&mut engine);
        assert_eq!(edges.len() + outputs.len(), 1);
        button(&mut engine, 2, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::Down, true, now);
        assert_eq!(take(&mut engine), (vec![], vec![]));
        button(&mut engine, 1, Button::Down, false, now);
        let (edges, outputs) = take(&mut engine);
        assert_eq!(edges.len() + outputs.len(), 1);
        for _ in 0..3 {
            button(&mut engine, 1, Button::Down, true, now);
        }
        engine.tick(at(now, 1000));
        let expected = if engine.mapped_mode() {
            InputEvent::MappedSystem {
                generation: 1,
                request: 8,
                action: SWITCH,
            }
        } else {
            InputEvent::System {
                generation: 1,
                action: SWITCH,
            }
        };
        assert_eq!(take(&mut engine), (vec![expected], vec![]));
        focus(&mut engine, GAME, with_shortcuts(Preset::desktop()));
        take(&mut engine);
        button(&mut engine, 1, Button::Down, true, now);
        button(&mut engine, 2, Button::BackLeft, false, now);
        button(&mut engine, 1, Button::Down, false, now);
        assert_eq!(take(&mut engine), (vec![], vec![]));
        button(&mut engine, 2, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::Down, true, now);
        assert_eq!(
            take(&mut engine).0,
            [InputEvent::System {
                generation: 2,
                action: SWITCH
            }]
        );
    }
}

#[test]
fn gamepad_shortcuts_do_not_acquire_or_depend_on_the_virtual_output_slot() {
    let now = Instant::now();
    let mut engine = gestures::handheld(now, GAME, with_shortcuts(Preset::gamepad()));
    attach(&mut engine, 3, vec![], [0.; 6], now);
    take(&mut engine);
    button(&mut engine, 2, Button::BackLeft, true, now);
    for _ in 0..2 {
        button(&mut engine, 1, Button::Down, true, now);
        button(&mut engine, 1, Button::Down, false, now);
        assert_eq!(
            take(&mut engine),
            (
                vec![InputEvent::System {
                    generation: 1,
                    action: SWITCH
                }],
                vec![]
            )
        );
        button(&mut engine, 3, Button::South, true, now);
        button(&mut engine, 3, Button::South, false, now);
        assert_eq!(
            take(&mut engine).1,
            [true, false]
                .map(|pressed| OutputEvent::Button(OutputButton::Gamepad(Button::South), pressed))
        );
    }
}

#[test]
fn mapped_switch_needs_live_sources_and_a_request_and_is_revoked_before_delivery() {
    let now = Instant::now();
    let mut engine = gestures::handheld(now, GAME, with_shortcuts(Preset::mapped_xbox()));
    attach(&mut engine, 3, vec![], [0.; 6], now);
    take(&mut engine);
    let chord = |engine: &mut Engine, id| {
        button(engine, id, Button::BackLeft, true, now);
        button(engine, id, Button::Down, true, now);
        button(engine, id, Button::Down, false, now);
        button(engine, id, Button::BackLeft, false, now);
    };
    engine.set_mapped_sources(Some([1, 2]));
    chord(&mut engine, 1);
    engine.set_mapped_active(true);
    chord(&mut engine, 1);
    engine.private_route.request = Some(4);
    chord(&mut engine, 3);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    chord(&mut engine, 1);
    engine.revoke_mapped(false);
    assert_eq!(take(&mut engine), (vec![], vec![]));
}

#[test]
fn close_uses_the_live_extra_binding_without_also_taking_a_screenshot() {
    let now = Instant::now();
    for (target, modifier, key) in [
        (UI, Button::BackLeft, Button::Extra),
        (GAME, Button::BackLeft, Button::Extra),
        (GAME, Button::Extra, Button::Down),
    ] {
        let mut preset = if target == UI {
            Preset::desktop()
        } else {
            Preset::mapped_xbox()
        };
        preset.fn_button = Some(modifier);
        preset.fn_bindings.insert(key, TOGGLE);
        let mut engine = gestures::handheld(now, target, preset);
        engine.keys = SystemKeys::PocketDs;
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.request = Some(5);
        assert!(engine.keyboard_capture(1, 1));
        let at = Instant::now();
        for (button, device) in [
            (modifier, 2),
            (key, if key == Button::Down { 1 } else { 2 }),
        ] {
            gestures::timed(&mut engine, device, button, true, at);
        }
        let expected = if target == UI {
            InputEvent::System {
                generation: 1,
                action: SystemAction::ToggleKeyboard,
            }
        } else {
            InputEvent::MappedSystem {
                generation: 1,
                request: 5,
                action: SystemAction::ToggleKeyboard,
            }
        };
        assert_eq!(take(&mut engine), (vec![expected], vec![]));
    }
}

#[test]
fn ui_cannot_inherit_game_bindings_and_rejected_keyboard_requests_do_not_rearm_fn() {
    let now = Instant::now();
    let mut preset = with_shortcuts(Preset::desktop());
    preset
        .bindings
        .insert(Button::South, Binding::System { action: SWITCH });
    preset.fn_bindings.insert(
        Button::North,
        Binding::System {
            action: SystemAction::Mute,
        },
    );
    preset.fn_bindings.insert(Button::West, Binding::Disabled);
    let mut engine = gestures::handheld(now, UI, preset);
    button(&mut engine, 2, Button::BackLeft, true, now);
    for key in [Button::South, Button::North, Button::West] {
        button(&mut engine, 1, key, true, now);
        button(&mut engine, 1, key, false, now);
        let (events, output) = take(&mut engine);
        assert!(output.is_empty());
        assert!(events
            .iter()
            .all(|event| matches!(event, InputEvent::Navigate { .. })));
        assert_eq!(events.is_empty(), key == Button::West);
    }
    button(&mut engine, 1, Button::East, true, now);
    button(&mut engine, 1, Button::East, false, now);
    button(&mut engine, 1, Button::Down, true, now);
    engine.tick_timeouts(at(now, 501));
    button(&mut engine, 1, Button::Down, true, now);
    button(&mut engine, 1, Button::Down, false, now);
    assert_eq!(
        take(&mut engine).0,
        [InputEvent::System {
            generation: 1,
            action: SystemAction::ToggleKeyboard
        }]
    );
    button(&mut engine, 1, Button::Down, true, now);
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::Navigate {
            action: Navigation::Down,
            ..
        }]
    ));
}

#[test]
fn stick_directions_use_the_same_table_without_repeating_a_crossing() {
    for mut preset in [Preset::desktop(), Preset::mapped_xbox()] {
        let now = Instant::now();
        preset.left_stick = StickConfig::for_mode(StickMode::Directions);
        preset.stick_directions[0][0] = application(":steam");
        preset
            .fn_bindings
            .insert(Button::Down, application(":steam"));
        assert_eq!(preset.compile_applications(18).unwrap(), [":steam"]);
        let mut engine = gestures::handheld(now, GAME, preset);
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.request = Some(7);
        engine.set_mapped_active(true);
        for value in [-1.0, -0.9, -1.0, 0.0] {
            axis(&mut engine, 1, Axis::LeftY, value, now);
        }
        let expected = if engine.mapped_mode() {
            InputEvent::MappedSystem {
                generation: 1,
                request: 7,
                action: SWITCH,
            }
        } else {
            InputEvent::System {
                generation: 1,
                action: SWITCH,
            }
        };
        assert_eq!(take(&mut engine), (vec![expected], vec![]));
    }
}

#[test]
fn a_resynchronized_modifier_cannot_leave_the_other_node_on_its_fn_layer() {
    let now = Instant::now();
    let mut engine = gestures::handheld(now, GAME, with_shortcuts(Preset::desktop()));
    button(&mut engine, 2, Button::BackLeft, true, now);
    engine.physical(
        PhysicalEvent::Resynchronized {
            device: 2,
            held: vec![],
            axes: [0.; 6],
        },
        now,
    );
    button(&mut engine, 1, Button::Down, true, now);
    assert_eq!(take(&mut engine), (vec![], vec![key(Key::Down, true)]));
}

#[test]
fn switch_never_runs_from_sleep_resync_or_an_observation() {
    let now = Instant::now();
    let mut engine = gestures::handheld(now, UI, with_shortcuts(Preset::desktop()));
    for step in 0..3 {
        match step {
            0 => engine.configure(InputCommand::SetMainAwake(false), now),
            1 => engine.configure(InputCommand::ObserveDevice(Some(1)), now),
            _ => engine.physical(
                PhysicalEvent::Resynchronized {
                    device: 2,
                    held: vec![Button::BackLeft],
                    axes: [0.; 6],
                },
                now,
            ),
        }
        button(&mut engine, 2, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::Down, true, now);
        engine.configure(InputCommand::SetMainAwake(true), now);
        engine.configure(InputCommand::ObserveDevice(None), now);
        button(&mut engine, 1, Button::Down, true, now);
        button(&mut engine, 1, Button::Down, false, now);
        button(&mut engine, 2, Button::BackLeft, false, now);
        assert!(!take(&mut engine).0.iter().any(|event| matches!(
            event,
            InputEvent::System { .. } | InputEvent::MappedSystem { .. }
        )));
    }
}
