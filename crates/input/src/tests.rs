use crate::{
    engine::{Effect, Engine},
    *,
};
use std::time::{Duration, Instant};

mod directions;
pub(crate) mod gestures;
mod recording;
mod shortcuts;

#[cfg(target_os = "linux")]
pub(crate) mod x11 {
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
    };

    pub(crate) struct PrivateDisplay(Child);

    impl Drop for PrivateDisplay {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    pub(crate) fn start() -> (PrivateDisplay, String) {
        let mut server = PrivateDisplay(
            Command::new("Xvfb")
                .args([
                    "-displayfd",
                    "1",
                    "-nolisten",
                    "tcp",
                    "-screen",
                    "0",
                    "800x600x24",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let number: u16 = number.trim().parse().expect("private Xvfb display number");
        (server, format!(":{number}"))
    }
}

#[test]
fn xbox_identity_uses_effective_base_controls_and_raw_sticks() {
    let mut preset = Preset::mapped_xbox();
    assert!(preset.xbox_identity());
    preset.bindings.insert(
        Button::East,
        Binding::GamepadButton {
            button: Button::East,
        },
    );
    assert!(preset.xbox_identity());
    preset.fn_button = Some(Button::East);
    assert!(!preset.xbox_identity());
    preset.fn_button = Some(Button::BackLeft);
    preset.xbox_sticks[0] = Some(XboxStick {
        target: StickSide::Left,
        adjusted: true,
    });
    assert!(!preset.xbox_identity());
    preset.xbox_sticks[0] = None;
    preset.bindings.insert(Button::East, Binding::Disabled);
    assert!(!preset.xbox_identity());
    assert!(!Preset::gamepad().xbox_identity());
}

#[test]
fn same_report_digital_fn_tap_owns_the_chord_until_release() {
    let mut engine = Engine::default();
    let now = Instant::now();
    let mut preset = Preset::mapped_xbox();
    preset.fn_button = Some(Button::West);
    preset.fn_bindings.insert(
        Button::South,
        Binding::GamepadButton {
            button: Button::LeftTrigger,
        },
    );
    attach_at(&mut engine, 1, "inputplumber:xb360", vec![], [0.; 6], now);
    focus(&mut engine, GAME, preset);
    engine.set_mapped_sources(Some([1, 2]));
    engine.set_mapped_active(true);
    take(&mut engine);
    let key = |button, pressed| PhysicalEvent::Button {
        device: 1,
        button,
        pressed,
    };
    let output = |button, down| OutputEvent::Button(OutputButton::Gamepad(button), down);
    engine.mapped_frame(
        1,
        &mut vec![
            key(Button::West, true),
            key(Button::South, true),
            key(Button::West, false),
        ],
        now,
    );
    assert_eq!(
        take(&mut engine),
        (vec![], vec![output(Button::LeftTrigger, true)])
    );
    assert!(!engine.private_fn_held());
    engine.mapped_frame(
        1,
        &mut vec![
            key(Button::South, false),
            key(Button::South, true),
            key(Button::South, false),
        ],
        now,
    );
    assert_eq!(
        take(&mut engine),
        (
            vec![],
            vec![
                output(Button::LeftTrigger, false),
                output(Button::South, true),
                output(Button::South, false)
            ]
        )
    );
}

#[test]
fn mapped_canceled_report_coalesces_keyboard_switch_and_release() {
    let now = Instant::now();
    let mut preset = Preset::mapped_xbox();
    preset
        .bindings
        .insert(Button::West, Binding::Key { key: Key::Control });
    for button in [Button::South, Button::East] {
        preset.bindings.insert(
            button,
            Binding::System {
                action: SystemAction::ToggleKeyboard,
            },
        );
    }
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, GAME, preset);
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(1);
    engine.set_mapped_active(true);
    engine.effects.clear();
    let mut frame = [Button::West, Button::South, Button::East]
        .map(|button| PhysicalEvent::Button {
            device: 1,
            button,
            pressed: true,
        })
        .to_vec();
    engine.mapped_frame(1, &mut frame, now);
    engine.revoke_mapped(true);
    assert_eq!(
        engine
            .effects
            .iter()
            .filter(|effect| matches!(
                effect,
                Effect::Event(InputEvent::MappedSystem {
                    action: SystemAction::ToggleKeyboard,
                    ..
                })
            ))
            .count(),
        1
    );
    assert!(!engine.effects.iter().any(|effect| matches!(
        effect,
        Effect::Output(OutputEvent::Button(OutputButton::Key(Key::Control), true))
    )));
}

#[test]
fn mapped_rearm_uses_hardware_center_for_raw_sticks_regardless_of_target() {
    use Axis::{LeftX, LeftY, RightX, RightY};
    use StickSide::{Left, Right};
    let now = Instant::now();
    let calibration = AxisCalibration {
        center: 3000,
        ..Default::default()
    };
    let mut axes = [0.; 6];
    for axis in [LeftX, RightX] {
        axes[axis.index()] = calibration.normalize(axis, 0);
        assert!(axes[axis.index()] < -0.06);
    }
    for (swapped, adjusted) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut engine = Engine::default();
        let mut preset = Preset::mapped_xbox();
        let targets = if swapped {
            [Right, Left]
        } else {
            [Left, Right]
        };
        preset.xbox_sticks = targets.map(|target| Some(XboxStick { target, adjusted }));
        preset.validate().unwrap();
        assert_eq!(preset.xbox_identity(), !swapped && !adjusted);
        attach(&mut engine, 1, vec![], axes, now);
        focus(&mut engine, GAME, preset);
        engine.set_mapped_sources(Some([1, 2]));
        // The first empty report must not replay the small Y residual.
        engine.physical(
            PhysicalEvent::Axis {
                device: 1,
                axis: Axis::LeftY,
                raw: 350,
                normalized: AxisCalibration::default().normalize(Axis::LeftY, 350),
            },
            now,
        );
        engine.set_mapped_active(true);
        engine.mapped_frame(1, &mut vec![], now);
        assert!(take(&mut engine).1.is_empty());
        let mut report = |axis, raw| {
            let normalized = if matches!(axis, LeftX | RightX) {
                calibration.normalize(axis, raw)
            } else {
                AxisCalibration::default().normalize(axis, raw)
            };
            engine.mapped_frame(
                1,
                &mut vec![PhysicalEvent::Axis {
                    device: 1,
                    axis,
                    raw,
                    normalized,
                }],
                now,
            );
            take(&mut engine).1
        };
        for ([x, y], target) in [[LeftX, LeftY], [RightX, RightY]].into_iter().zip(targets) {
            let [tx, ty] = match target {
                Left => [LeftX, LeftY],
                Right => [RightX, RightY],
            };
            for (axis, output_axis, raw) in [(y, ty, 1), (y, ty, 0), (x, tx, -16000), (x, tx, 0)] {
                let output = report(axis, raw);
                if adjusted {
                    assert!(output.is_empty());
                } else {
                    assert_eq!(output, [OutputEvent::RawAxis(output_axis, raw)]);
                }
            }
            if adjusted {
                assert!(report(x, 3000).is_empty());
                assert!(matches!(report(x, -16000).as_slice(),
                    [OutputEvent::RawAxis(axis, value)] if *axis == tx && *value < 0 && *value != -16000
                ));
            }
        }
    }
}

#[test]
fn mapped_rearm_ignores_old_stick_movement_inside_hardware_tolerance() {
    let now = Instant::now();
    let mut preset = Preset::mapped_xbox();
    preset.left_stick = StickConfig::for_mode(StickMode::Mouse);
    preset.left_stick.deadzone = 0.01;
    preset.left_stick.hysteresis = 0.01;
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, GAME, preset);
    engine.set_mapped_sources(Some([1, 2]));
    axis(&mut engine, 1, Axis::LeftX, 0.05, now);
    engine.set_mapped_active(true);
    engine.effects.clear();
    engine.tick(now);
    engine.tick(at(now, 25));
    assert!(!engine
        .effects
        .iter()
        .any(|effect| matches!(effect, Effect::Output(OutputEvent::Move(..)))));
    axis(&mut engine, 1, Axis::LeftX, 0.0, at(now, 26));
    axis(&mut engine, 1, Axis::LeftX, 0.8, at(now, 27));
    engine.tick(at(now, 40));
    assert!(engine
        .effects
        .iter()
        .any(|effect| matches!(effect, Effect::Output(OutputEvent::Move(..)))));
}

#[test]
fn retired_mapped_frame_can_reconcile_held_input_without_replaying_it() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![Button::South], [0.0; 6], now);
    focus(&mut engine, GAME, Preset::mapped_xbox());
    engine.set_mapped_sources(Some([1, 2]));
    assert!(!engine.private_gamepad_released());
    engine.effects.clear();
    engine.physical(
        PhysicalEvent::Resynchronized {
            device: 1,
            held: vec![],
            axes: [0.0; 6],
        },
        now,
    );
    assert!(engine.private_gamepad_released());
    assert!(!engine
        .effects
        .iter()
        .any(|effect| matches!(effect, Effect::Output(_))));
}

const GAME: Target = Target::Game { window: 11 };
const UI: Target = Target::Ui { window: 22 };

fn with_keyboard(mut preset: Preset) -> Preset {
    preset.fn_bindings.insert(
        Button::Up,
        Binding::System {
            action: SystemAction::ToggleKeyboard,
        },
    );
    preset
}

pub(crate) fn mapped_shortcuts(preset: Preset, version: u64) -> Preset {
    let mut preset = with_keyboard(preset);
    preset.fn_bindings.insert(
        Button::Down,
        Binding::SwitchApplication {
            id: "monitor.desktop".into(),
        },
    );
    assert_eq!(
        preset.compile_applications(version).unwrap(),
        ["monitor.desktop"]
    );
    preset
}

fn at(start: Instant, millis: u64) -> Instant {
    start + Duration::from_millis(millis)
}

fn focus(engine: &mut Engine, target: Target, preset: Preset) {
    let generation = engine.generation + 1;
    assert!(engine.begin_focus(generation));
    engine
        .confirm_focus(generation, target, preset, None)
        .unwrap();
}

#[test]
fn coverage_reports_survive_the_main_gate_without_signalling_activity() {
    let mut engine = Engine::default();
    let now = Instant::now();
    engine.configure(InputCommand::SetIdleTracking(true), now);
    engine.configure(InputCommand::SetMainAwake(false), now);
    engine.effects.clear();
    for (reliable, direct, proxy) in [
        (true, false, false),
        (false, true, false),
        (true, false, true),
    ] {
        let coverage = ActivityCoverage {
            observed_at: now,
            reliable,
            direct,
            proxy,
        };
        engine.physical(
            PhysicalEvent::LocalActivity {
                active: false,
                coverage,
            },
            now,
        );
        assert!(matches!(
            engine.effects.as_slice(),
            [Effect::Event(InputEvent::ActivityCoverage(received))] if *received == coverage
        ));
        engine.effects.clear();
    }
}

#[test]
fn main_wake_consumes_button_until_release_and_ignores_stick_drift() {
    let mut engine = Engine::default();
    let now = Instant::now();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    engine.effects.clear();
    engine.configure(InputCommand::SetIdleTracking(true), now);
    engine.physical(
        PhysicalEvent::Axis {
            device: 1,
            axis: Axis::LeftX,
            raw: 1200,
            normalized: 0.08,
        },
        now,
    );
    assert!(!engine
        .effects
        .iter()
        .any(|e| matches!(e, Effect::Event(InputEvent::Activity))));
    engine.effects.clear();
    engine.configure(InputCommand::SetMainAwake(false), now);
    engine.physical(
        PhysicalEvent::Button {
            device: 1,
            button: Button::South,
            pressed: true,
        },
        now,
    );
    assert!(engine
        .effects
        .iter()
        .any(|e| matches!(e, Effect::Event(InputEvent::Activity))));
    assert!(!engine.effects.iter().any(|e| matches!(
        e,
        Effect::Event(InputEvent::Navigate { .. })
            | Effect::Output(_)
            | Effect::KeyboardOutput { .. }
    )));
    engine.configure(InputCommand::SetMainAwake(true), now);
    engine.effects.clear();
    engine.physical(
        PhysicalEvent::Button {
            device: 1,
            button: Button::South,
            pressed: false,
        },
        now,
    );
    assert!(!engine
        .effects
        .iter()
        .any(|e| matches!(e, Effect::Event(InputEvent::Navigate { .. }))));
    engine.effects.clear();
    engine.physical(
        PhysicalEvent::Button {
            device: 1,
            button: Button::South,
            pressed: true,
        },
        now,
    );
    assert!(engine
        .effects
        .iter()
        .any(|e| matches!(e, Effect::Event(InputEvent::Navigate { pressed: true, .. }))));
}

#[test]
fn main_dark_keeps_bottom_idle_timer_and_activity_from_held_controls() {
    let mut engine = Engine::default();
    let now = Instant::now();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, UI, Preset::desktop());
    engine.configure(InputCommand::SetIdleTracking(true), now);
    engine.configure(InputCommand::SetBottomState(BottomState::On), now);
    engine.configure(InputCommand::SetBottomTimeout(5), now);
    engine.configure(InputCommand::SetMainAwake(false), now);
    engine.physical(
        PhysicalEvent::Button {
            device: 1,
            button: Button::South,
            pressed: true,
        },
        now,
    );
    engine.effects.clear();
    engine.tick(now + Duration::from_secs(6));
    assert!(engine
        .effects
        .iter()
        .any(|e| matches!(e, Effect::Event(InputEvent::Activity))));
    assert!(engine
        .effects
        .iter()
        .any(|e| matches!(e, Effect::Event(InputEvent::BottomIdle))));
}

fn attach(engine: &mut Engine, id: u64, buttons: Vec<Button>, axes: [f32; 6], now: Instant) {
    attach_at(engine, id, "synthetic", buttons, axes, now);
}

fn attach_at(
    engine: &mut Engine,
    id: u64,
    path: &str,
    buttons: Vec<Button>,
    axes: [f32; 6],
    now: Instant,
) {
    let info = DeviceInfo {
        id,
        name: "fixture".into(),
        path: path.into(),
        buttons: Button::ALL.to_vec(),
        axes: Axis::ALL.to_vec(),
    };
    engine.physical(
        PhysicalEvent::Connect {
            info,
            held: buttons,
            axes,
        },
        now,
    );
}

fn button(engine: &mut Engine, device: u64, button: Button, pressed: bool, now: Instant) {
    engine.physical(
        PhysicalEvent::Button {
            device,
            button,
            pressed,
        },
        now,
    );
}

fn axis(engine: &mut Engine, device: u64, axis: Axis, normalized: f32, now: Instant) {
    engine.physical(
        PhysicalEvent::Axis {
            device,
            axis,
            raw: 0,
            normalized,
        },
        now,
    );
}

fn take(engine: &mut Engine) -> (Vec<InputEvent>, Vec<OutputEvent>) {
    let (mut events, mut output) = (Vec::new(), Vec::new());
    for effect in engine.effects.drain(..) {
        match effect {
            Effect::Event(event) => events.push(event),
            Effect::Shortcut { event, lease } => {
                if lease.current() {
                    events.push(event);
                }
            }
            Effect::Output(event) => output.push(event),
            Effect::KeyboardOutput { key, pressed } => {
                output.push(OutputEvent::Button(OutputButton::Key(key), pressed))
            }
        }
    }
    (events, output)
}

fn home(engine: &mut Engine) -> Vec<HomeAction> {
    take(engine)
        .0
        .into_iter()
        .filter_map(|event| {
            if let InputEvent::Home { action, .. } = event {
                Some(action)
            } else {
                None
            }
        })
        .collect()
}

fn mouse(pressed: bool) -> OutputEvent {
    OutputEvent::Button(OutputButton::Mouse(MouseButton::Left), pressed)
}

#[test]
fn menu_suspension_keeps_global_controls_but_never_emits_application_output() {
    let mut engine = Engine::default();
    let now = Instant::now();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, GAME, Preset::desktop());
    button(&mut engine, 1, Button::South, true, now);
    take(&mut engine);
    let generation = engine.generation + 1;
    assert!(engine.begin_focus(generation));
    engine.suspend_controls();
    take(&mut engine); // the old held binding has been neutralized
    for key in [Button::South, Button::East, Button::Up] {
        button(&mut engine, 1, key, true, now);
        button(&mut engine, 1, key, false, now);
    }
    axis(&mut engine, 1, Axis::LeftX, 1.0, now);
    axis(&mut engine, 1, Axis::RightY, 1.0, now);
    engine.tick(now + Duration::from_millis(20));
    let (events, output) = take(&mut engine);
    assert!(output.is_empty());
    assert!(!events
        .iter()
        .any(|e| matches!(e, InputEvent::Navigate { .. })));
    button(&mut engine, 1, Button::QuickAccess, true, now);
    button(&mut engine, 1, Button::QuickAccess, false, now);
    assert!(take(&mut engine)
        .0
        .iter()
        .any(|e| matches!(e, InputEvent::QuickAccess { generation: g, .. } if *g == generation)));
    engine.configure(InputCommand::SetDoubleClick(false), now);
    button(&mut engine, 1, Button::Home, true, now);
    button(&mut engine, 1, Button::Home, false, now);
    assert_eq!(home(&mut engine), vec![HomeAction::ShowHome]);
    // A stale confirmation cannot prepare a menu as an application target.
    engine
        .confirm_focus(generation, GAME, Preset::desktop(), None)
        .unwrap();
    assert_eq!(engine.target, Target::Disabled);
    assert!(engine.begin_focus(generation + 1));
    engine
        .confirm_focus(generation + 1, GAME, Preset::desktop(), None)
        .unwrap();
    assert_eq!(engine.target, GAME);
}
fn key(key: Key, pressed: bool) -> OutputEvent {
    OutputEvent::Button(OutputButton::Key(key), pressed)
}

#[test]
fn serde_default_inheritance_and_preset_validation() {
    let desktop: Preset =
        serde_json::from_str(r#"{"bindings":{"south":{"kind":"disabled"}}}"#).unwrap();
    assert_eq!(desktop.binding(Button::South), Binding::Disabled);
    assert_eq!(
        desktop.binding(Button::East),
        Binding::Key { key: Key::Escape }
    );
    assert_eq!(desktop.fn_button, None);
    assert!(desktop.fn_bindings.is_empty());
    assert_eq!(desktop.fn_left_stick, None);
    assert_eq!(desktop.fn_right_stick, None);
    let gamepad = Preset::gamepad();
    let json = serde_json::to_string(&gamepad).unwrap();
    assert_eq!(serde_json::from_str::<Preset>(&json).unwrap(), gamepad);
    assert!(gamepad.validate().is_ok());
    let mut invalid = desktop;
    invalid
        .bindings
        .insert(Button::Home, Binding::Key { key: Key::Enter });
    assert!(invalid.validate().is_err());
    invalid.bindings.remove(&Button::Home);
    invalid.bindings.insert(
        Button::South,
        Binding::Chord {
            keys: vec![Key::Alt, Key::Alt],
        },
    );
    assert!(invalid.validate().is_err());
    invalid.bindings.insert(Button::South, Binding::Disabled);
    invalid.left_stick.deadzone = f32::NAN;
    assert!(invalid.validate().is_err());
}

#[test]
fn fn_overrides_can_be_saved_before_a_source_is_selected() {
    let preset = Preset {
        fn_bindings: [
            (Button::South, Binding::Disabled),
            (Button::Share, Binding::Key { key: Key::F1 }),
        ]
        .into(),
        fn_left_stick: Some(StickConfig::for_mode(StickMode::Scroll)),
        ..Preset::desktop()
    };
    assert!(preset.validate().is_ok());
    assert_eq!(
        preset.binding(Button::South),
        Binding::Key { key: Key::Enter }
    );
    assert_eq!(
        preset.binding_for_layer(Button::East, true),
        preset.binding(Button::East)
    );
    assert_eq!(
        preset.binding_for_layer(Button::South, true),
        Binding::Disabled
    );
    assert_eq!(preset.stick_for_layer(0, true).mode, StickMode::Scroll);
    let json = serde_json::to_string(&preset).unwrap();
    assert_eq!(serde_json::from_str::<Preset>(&json).unwrap(), preset);

    for button in [Button::Home, Button::QuickAccess] {
        let mut invalid = preset.clone();
        invalid.fn_button = Some(button);
        assert!(invalid.validate().is_err());
        invalid.fn_button = None;
        invalid
            .fn_bindings
            .insert(button, Binding::Key { key: Key::A });
        assert!(invalid.validate().is_err());
        assert_eq!(invalid.binding_for_layer(button, true), Binding::Disabled);
    }
    for button in [Button::Share, Button::Dots, Button::Extra] {
        let mut gamepad = Preset::gamepad();
        assert_eq!(gamepad.binding(button), Binding::Disabled);
        gamepad
            .bindings
            .insert(Button::South, Binding::GamepadButton { button });
        assert!(gamepad.validate().is_err());
    }
    let mut gamepad = Preset::gamepad();
    gamepad.fn_button = Some(Button::BackRight);
    assert!(gamepad.validate().is_err());
    gamepad.fn_button = None;
    gamepad.fn_right_stick = Some(StickConfig::for_mode(StickMode::Disabled));
    assert!(gamepad.validate().is_err());
}

#[test]
fn paired_controller_fn_latches_button_outputs_and_keeps_other_devices_independent() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach_at(
        &mut engine,
        1,
        "inputplumber:keyboard",
        vec![],
        [0.0; 6],
        now,
    );
    attach_at(&mut engine, 2, "inputplumber:xb360", vec![], [0.0; 6], now);
    attach(&mut engine, 3, vec![], [0.0; 6], now);
    let preset = Preset {
        bindings: [
            (Button::BackLeft, Binding::Key { key: Key::F1 }),
            (Button::West, Binding::Key { key: Key::Tab }),
        ]
        .into(),
        fn_button: Some(Button::BackLeft),
        fn_bindings: [
            (
                Button::South,
                Binding::Chord {
                    keys: vec![Key::Control, Key::A],
                },
            ),
            (Button::East, Binding::Disabled),
        ]
        .into(),
        ..Preset::desktop()
    };
    focus(&mut engine, GAME, preset);
    engine.configure(InputCommand::SetDoubleClick(false), now);
    take(&mut engine);

    button(&mut engine, 1, Button::BackLeft, true, now);
    button(&mut engine, 2, Button::South, true, now);
    button(&mut engine, 2, Button::East, true, now);
    button(&mut engine, 2, Button::West, true, now);
    button(&mut engine, 3, Button::South, true, now);
    for button_code in [Button::Home, Button::QuickAccess] {
        button(&mut engine, 1, button_code, true, now);
        button(&mut engine, 1, button_code, false, now);
    }
    let (events, outputs) = take(&mut engine);
    assert!(matches!(
        events.as_slice(),
        [
            InputEvent::Home {
                action: HomeAction::ShowHome,
                ..
            },
            InputEvent::QuickAccess { .. }
        ]
    ));
    assert_eq!(
        outputs,
        [
            key(Key::Control, true),
            key(Key::A, true),
            key(Key::Tab, true),
            key(Key::Enter, true),
        ]
    );

    button(&mut engine, 1, Button::BackLeft, false, now);
    button(&mut engine, 2, Button::South, false, now);
    button(&mut engine, 2, Button::East, false, now);
    button(&mut engine, 2, Button::West, false, now);
    button(&mut engine, 2, Button::South, true, now);
    button(&mut engine, 3, Button::South, false, now);
    button(&mut engine, 2, Button::South, false, now);
    assert_eq!(
        take(&mut engine).1,
        [
            key(Key::A, false),
            key(Key::Control, false),
            key(Key::Tab, false),
            key(Key::Enter, false),
        ]
    );
}

#[test]
fn paired_fn_clears_on_focus_change_and_node_loss_until_physical_release() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach_at(
        &mut engine,
        1,
        "inputplumber:keyboard",
        vec![],
        [0.0; 6],
        now,
    );
    attach_at(&mut engine, 2, "inputplumber:xb360", vec![], [0.0; 6], now);
    let preset = Preset {
        fn_button: Some(Button::BackLeft),
        fn_bindings: [(Button::South, Binding::Key { key: Key::F2 })].into(),
        ..Preset::desktop()
    };
    focus(&mut engine, GAME, preset.clone());

    for loss in [false, true] {
        button(&mut engine, 1, Button::BackLeft, true, now);
        button(&mut engine, 2, Button::South, true, now);
        assert_eq!(take(&mut engine).1, [key(Key::F2, true)]);
        if loss {
            engine.physical(PhysicalEvent::Disconnect { device: 1 }, now);
            attach_at(
                &mut engine,
                1,
                "inputplumber:keyboard",
                vec![Button::BackLeft],
                [0.0; 6],
                now,
            );
        } else {
            focus(&mut engine, GAME, preset.clone());
        }
        assert_eq!(take(&mut engine).1, [key(Key::F2, false)]);
        button(&mut engine, 2, Button::South, false, now);
        button(&mut engine, 2, Button::South, true, now);
        button(&mut engine, 2, Button::South, false, now);
        button(&mut engine, 1, Button::BackLeft, false, now);
        assert_eq!(
            take(&mut engine).1,
            [key(Key::Enter, true), key(Key::Enter, false)]
        );
    }
}

#[test]
fn fn_sticks_require_recenter_only_when_their_output_changes() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    let preset = Preset {
        fn_button: Some(Button::Extra),
        fn_left_stick: Some(StickConfig {
            deadzone: 0.5,
            speed: 60.0,
            ..StickConfig::for_mode(StickMode::Scroll)
        }),
        ..Preset::desktop()
    };
    focus(&mut engine, GAME, preset);
    engine.tick(now);
    axis(&mut engine, 1, Axis::LeftX, 1.0, now);
    engine.tick(at(now, 30));
    assert!(matches!(take(&mut engine).1.as_slice(), [OutputEvent::Move(x, 0)] if *x > 0));

    axis(&mut engine, 1, Axis::RightY, 0.8, at(now, 31));
    button(&mut engine, 1, Button::Extra, true, at(now, 31));
    axis(&mut engine, 1, Axis::LeftX, 0.4, at(now, 40));
    axis(&mut engine, 1, Axis::LeftX, 1.0, at(now, 41));
    engine.tick(at(now, 60));
    assert!(matches!(take(&mut engine).1.as_slice(), [OutputEvent::Move(0, y)] if *y > 0));

    axis(&mut engine, 1, Axis::LeftX, 0.1, at(now, 61));
    axis(&mut engine, 1, Axis::LeftX, 1.0, at(now, 62));
    engine.tick(at(now, 90));
    assert!(matches!(
        take(&mut engine).1.as_slice(),
        [OutputEvent::Move(0, y), OutputEvent::Scroll(1, 0)] if *y > 0
    ));
    button(&mut engine, 1, Button::Extra, false, at(now, 91));
    engine.tick(at(now, 120));
    assert!(matches!(take(&mut engine).1.as_slice(), [OutputEvent::Move(0, y)] if *y > 0));
}

#[test]
fn digital_direction_and_system_bindings_round_trip_and_validate() {
    let old: Preset =
        serde_json::from_str(r#"{"bindings":{"south":{"kind":"disabled"}}}"#).unwrap();
    let old_json = serde_json::to_value(&old).unwrap();
    for field in [
        "stick_directions",
        "fn_stick_directions",
        "fn_stick_direction_inherit",
    ] {
        assert!(old_json.get(field).is_none());
    }
    assert_eq!(
        old.directions_for_layer(0, true),
        &[
            Binding::Disabled,
            Binding::Disabled,
            Binding::Disabled,
            Binding::Disabled
        ]
    );

    let mut preset = Preset::desktop();
    preset.left_stick = StickConfig::for_mode(StickMode::Directions);
    preset.stick_directions[0][0] = Binding::Chord {
        keys: vec![Key::Control, Key::W],
    };
    preset.fn_stick_directions[0] = Some(preset.stick_directions[0].clone());
    preset.fn_stick_directions[0].as_mut().unwrap()[0] = Binding::System {
        action: SystemAction::BrightnessUp,
    };
    preset.bindings.insert(Button::Right, Binding::Pointer);
    assert!(preset.validate().is_ok());
    let json = serde_json::to_string(&preset).unwrap();
    assert_eq!(serde_json::from_str::<Preset>(&json).unwrap(), preset);
    assert!(serde_json::from_str::<Preset>(&json.replace("brightness_up", "shutdown")).is_err());

    for binding in [
        Binding::Pointer,
        Binding::Chord {
            keys: vec![Key::Alt, Key::Alt],
        },
        Binding::Chord { keys: vec![Key::A] },
        Binding::GamepadButton {
            button: Button::Home,
        },
        Binding::Scroll {
            horizontal: 0,
            vertical: 0,
        },
    ] {
        let mut invalid = preset.clone();
        invalid.stick_directions[0][0] = binding.clone();
        assert!(invalid.validate().is_err());
        invalid.stick_directions[0][0] = Binding::Disabled;
        invalid.fn_stick_directions[0].as_mut().unwrap()[0] = binding;
        assert!(invalid.validate().is_err());
    }
    for source in [Button::South, Button::Home, Button::QuickAccess] {
        let mut invalid = preset.clone();
        invalid.fn_bindings.insert(source, Binding::Pointer);
        assert!(invalid.validate().is_err());
    }
    let mut unresolved = preset.clone();
    unresolved.fn_stick_direction_inherit[0][0] = true;
    assert!(unresolved.validate().is_err());
    unresolved.fn_stick_directions[0].as_mut().unwrap()[0] =
        unresolved.stick_directions[0][0].clone();
    assert!(unresolved.validate().is_ok());
    for mut gamepad in [Preset::gamepad(), Preset::mapped_xbox()] {
        gamepad.bindings.insert(
            Button::South,
            Binding::System {
                action: SystemAction::Mute,
            },
        );
        assert_eq!(
            gamepad.validate().is_ok(),
            gamepad.mode == OutputMode::MappedXbox
        );
    }
}

#[test]
fn digital_stick_directions_use_independent_hysteresis_and_share_output_holds() {
    let now = Instant::now();
    let mut engine = Engine::default();
    let mut preset = Preset::desktop();
    preset.left_stick = StickConfig {
        invert_y: true,
        ..StickConfig::for_mode(StickMode::Directions)
    };
    preset.stick_directions[0][0] = Binding::Chord {
        keys: vec![Key::Shift, Key::A],
    };
    preset.stick_directions[0][1] = Binding::Key { key: Key::A };
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, GAME, preset);
    axis(&mut engine, 1, Axis::LeftY, 0.4, now);
    assert!(take(&mut engine).1.is_empty());
    axis(&mut engine, 1, Axis::LeftY, 0.5, now);
    assert_eq!(
        take(&mut engine).1,
        [key(Key::Shift, true), key(Key::A, true)]
    );

    axis(&mut engine, 1, Axis::LeftX, 0.6, now);
    axis(&mut engine, 1, Axis::LeftY, 0.4, now);
    assert!(take(&mut engine).1.is_empty());
    axis(&mut engine, 1, Axis::LeftY, 0.3, now);
    axis(&mut engine, 1, Axis::LeftX, 0.4, now);
    assert_eq!(take(&mut engine).1, [key(Key::Shift, false)]);
    axis(&mut engine, 1, Axis::LeftX, 0.3, now);
    assert_eq!(take(&mut engine).1, [key(Key::A, false)]);
}

#[test]
fn fn_changes_only_the_live_direction_and_waits_for_its_own_deadzone() {
    for mut preset in [Preset::desktop(), Preset::mapped_xbox()] {
        let now = Instant::now();
        let mut engine = Engine::default();
        preset.left_stick = StickConfig::for_mode(StickMode::Directions);
        let dz = preset.left_stick.deadzone;
        let edge = dz + preset.left_stick.hysteresis;
        preset.stick_directions[0][0] = Binding::Key { key: Key::W };
        preset.stick_directions[0][1] = Binding::Key { key: Key::D };
        let mut layer = preset.stick_directions[0].clone();
        layer[1] = Binding::Key { key: Key::F };
        layer[2] = Binding::Key { key: Key::S };
        preset.fn_stick_directions[0] = Some(layer);
        preset.fn_stick_direction_inherit[0][0] = true;
        preset.validate().unwrap();
        attach_at(&mut engine, 1, "inputplumber:xb360", vec![], [0.; 6], now);
        attach_at(
            &mut engine,
            2,
            "inputplumber:keyboard",
            vec![],
            [0.; 6],
            now,
        );
        focus(&mut engine, GAME, preset);
        engine.set_mapped_sources(Some([1, 2]));
        engine.set_mapped_active(true);
        take(&mut engine);
        axis(&mut engine, 1, Axis::LeftY, -edge, now);
        button(&mut engine, 2, Button::BackLeft, true, now);
        button(&mut engine, 2, Button::BackLeft, false, now);
        assert_eq!(take(&mut engine).1, [key(Key::W, true)]);
        axis(&mut engine, 1, Axis::LeftX, edge, now);
        button(&mut engine, 2, Button::BackLeft, true, now);
        assert_eq!(take(&mut engine).1, [key(Key::D, true), key(Key::D, false)]);
        axis(&mut engine, 1, Axis::LeftX, dz + 0.01, now);
        button(&mut engine, 2, Button::BackLeft, false, now);
        axis(&mut engine, 1, Axis::LeftY, -0.9, now);
        button(&mut engine, 2, Button::BackLeft, true, now);
        axis(&mut engine, 1, Axis::LeftX, 0.9, now);
        assert!(take(&mut engine).1.is_empty());
        axis(&mut engine, 1, Axis::LeftX, dz, now);
        axis(&mut engine, 1, Axis::LeftX, edge, now);
        assert_eq!(take(&mut engine).1, [key(Key::F, true)]);
        button(&mut engine, 2, Button::BackLeft, false, now);
        axis(&mut engine, 1, Axis::LeftY, edge, now);
        assert_eq!(
            take(&mut engine).1,
            [key(Key::F, false), key(Key::W, false)]
        );
        // Down was already active but disabled. It needs its own release too.
        button(&mut engine, 2, Button::BackLeft, true, now);
        axis(&mut engine, 1, Axis::LeftX, 0.0, now);
        assert!(take(&mut engine).1.is_empty());
        axis(&mut engine, 1, Axis::LeftY, dz, now);
        axis(&mut engine, 1, Axis::LeftY, edge, now);
        engine.physical(PhysicalEvent::Disconnect { device: 2 }, now);
        assert_eq!(take(&mut engine).1, [key(Key::S, true), key(Key::S, false)]);
    }
}

#[test]
fn fn_keeps_shared_chord_keys_and_the_original_direction_repeat_deadline() {
    for mut preset in [Preset::desktop(), Preset::mapped_xbox()] {
        let mut engine = Engine::default();
        let now = Instant::now();
        preset.left_stick = StickConfig::for_mode(StickMode::Directions);
        preset.stick_directions[0] = [
            Binding::Chord {
                keys: vec![Key::Control, Key::W],
            },
            Binding::Chord {
                keys: vec![Key::Control, Key::D],
            },
            Binding::System {
                action: SystemAction::VolumeUp,
            },
            Binding::Disabled,
        ];
        let mut layer = preset.stick_directions[0].clone();
        layer[1] = Binding::Disabled;
        preset.fn_stick_directions[0] = Some(layer);
        preset.validate().unwrap();
        attach(&mut engine, 1, vec![], [0.; 6], now);
        focus(&mut engine, GAME, preset);
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.request = Some(3);
        engine.set_mapped_active(true);
        take(&mut engine);
        axis(&mut engine, 1, Axis::LeftY, -1., now);
        axis(&mut engine, 1, Axis::LeftX, 1., now);
        button(&mut engine, 1, Button::BackLeft, true, now);
        assert_eq!(
            take(&mut engine).1,
            [
                key(Key::Control, true),
                key(Key::W, true),
                key(Key::D, true),
                key(Key::D, false)
            ]
        );
        axis(&mut engine, 1, Axis::LeftY, 1., now);
        let (press, released) = take(&mut engine);
        assert_eq!(released, [key(Key::W, false), key(Key::Control, false)]);
        assert!(matches!(
            &press[..],
            [InputEvent::System {
                action: SystemAction::VolumeUp,
                ..
            } | InputEvent::MappedSystem {
                action: SystemAction::VolumeUp,
                ..
            }]
        ));
        button(&mut engine, 1, Button::BackLeft, false, at(now, 300));
        engine.tick(at(now, 359));
        assert!(take(&mut engine).0.is_empty());
        engine.tick(at(now, 360));
        assert_eq!(take(&mut engine).0, press);
    }
}

#[test]
fn changed_fn_direction_table_releases_and_blocks_only_its_controller_and_stick() {
    let now = Instant::now();
    let mut engine = Engine::default();
    let mut preset = Preset::desktop();
    preset.fn_button = Some(Button::Extra);
    preset.left_stick = StickConfig::for_mode(StickMode::Directions);
    preset.right_stick = preset.left_stick;
    preset.stick_directions[0][1] = Binding::Key { key: Key::D };
    preset.stick_directions[1][1] = Binding::Key { key: Key::F };
    let mut overlay = preset.stick_directions[0].clone();
    overlay[1] = Binding::Key { key: Key::A };
    preset.fn_stick_directions[0] = Some(overlay);
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    attach(&mut engine, 2, vec![], [0.0; 6], now);
    focus(&mut engine, GAME, preset);
    axis(&mut engine, 1, Axis::LeftX, 0.8, now);
    axis(&mut engine, 1, Axis::RightX, 0.8, now);
    axis(&mut engine, 2, Axis::LeftX, 0.8, now);
    assert_eq!(take(&mut engine).1, [key(Key::D, true), key(Key::F, true)]);
    button(&mut engine, 1, Button::Extra, true, now);
    axis(&mut engine, 2, Axis::LeftX, 0.0, now);
    assert_eq!(take(&mut engine).1, [key(Key::D, false)]);
    axis(&mut engine, 1, Axis::LeftX, 0.6, now);
    axis(&mut engine, 1, Axis::LeftY, 0.6, now);
    axis(&mut engine, 1, Axis::LeftX, 0.0, now);
    assert!(take(&mut engine).1.is_empty());
    axis(&mut engine, 1, Axis::LeftY, 0.0, now);
    axis(&mut engine, 1, Axis::LeftX, 0.8, now);
    assert_eq!(take(&mut engine).1, [key(Key::A, true)]);
    button(&mut engine, 1, Button::Extra, false, now);
    assert_eq!(take(&mut engine).1, [key(Key::A, false)]);
    engine.physical(PhysicalEvent::Disconnect { device: 1 }, now);
    assert_eq!(take(&mut engine).1, [key(Key::F, false)]);
}

#[test]
fn dpad_pointer_cancels_opposites_normalizes_diagonals_and_stops_on_release() {
    let now = Instant::now();
    let mut engine = Engine::default();
    let mut preset = Preset::desktop();
    preset.fn_button = Some(Button::Extra);
    preset.fn_bindings.remove(&Button::Up);
    preset.fn_bindings.insert(Button::Right, Binding::Disabled);
    for source in [Button::Up, Button::Right, Button::Down, Button::Left] {
        preset.bindings.insert(source, Binding::Pointer);
    }
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, GAME, preset.clone());
    engine.tick(now);
    button(&mut engine, 1, Button::Right, true, now);
    button(&mut engine, 1, Button::Extra, true, now);
    engine.tick(at(now, 20));
    assert_eq!(take(&mut engine).1, [OutputEvent::Move(20, 0)]);
    button(&mut engine, 1, Button::Up, true, at(now, 20));
    engine.tick(at(now, 40));
    assert_eq!(take(&mut engine).1, [OutputEvent::Move(14, -14)]);
    button(&mut engine, 1, Button::Left, true, at(now, 40));
    engine.tick(at(now, 60));
    assert_eq!(take(&mut engine).1, [OutputEvent::Move(0, -20)]);
    button(&mut engine, 1, Button::Down, true, at(now, 60));
    engine.tick(at(now, 80));
    assert!(take(&mut engine).1.is_empty());
    for source in [Button::Up, Button::Right, Button::Down, Button::Left] {
        button(&mut engine, 1, source, false, at(now, 100));
    }
    engine.tick(at(now, 100));
    assert!(take(&mut engine).1.is_empty());
    button(&mut engine, 1, Button::Right, true, at(now, 100));
    engine.tick(at(now, 120));
    assert!(take(&mut engine).1.is_empty());

    button(&mut engine, 1, Button::Up, true, at(now, 120));
    focus(&mut engine, GAME, preset);
    engine.tick(at(now, 140));
    assert!(take(&mut engine).1.is_empty());
    button(&mut engine, 1, Button::Up, false, at(now, 140));
    button(&mut engine, 1, Button::Up, true, at(now, 140));
    engine.tick(at(now, 160));
    assert_eq!(take(&mut engine).1, [OutputEvent::Move(0, -20)]);
}

#[test]
fn continuous_pointer_motion_starts_at_the_first_edge_after_an_idle_wait() {
    let now = Instant::now();
    for stick in [false, true] {
        let mut engine = Engine::default();
        let mut preset = Preset::desktop();
        preset.bindings.insert(Button::Right, Binding::Pointer);
        preset.left_stick.speed = 1000.0;
        attach(&mut engine, 1, vec![], [0.0; 6], now);
        focus(&mut engine, GAME, preset);
        engine.tick(now);

        let first = at(now, 750);
        if stick {
            axis(&mut engine, 1, Axis::LeftX, 1.0, first);
        } else {
            button(&mut engine, 1, Button::Right, true, first);
        }
        engine.tick(first);
        assert!(take(&mut engine).1.is_empty());
        for delay in [5, 10] {
            engine.tick(at(first, delay));
            assert_eq!(take(&mut engine).1, [OutputEvent::Move(5, 0)]);
        }
    }
}

#[test]
fn system_actions_repeat_only_while_held_in_a_live_game_context() {
    let now = Instant::now();
    let mut engine = Engine::default();
    let mut preset = Preset::desktop();
    let volume = SystemAction::VolumeUp;
    let mute = SystemAction::Mute;
    let switcher = SystemAction::Switcher;
    for (source, action) in [
        (Button::South, volume),
        (Button::East, mute),
        (Button::North, switcher),
        (Button::West, volume),
    ] {
        preset.bindings.insert(source, Binding::System { action });
    }
    let event = |generation, action| InputEvent::System { generation, action };
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(&mut engine, GAME, preset.clone());
    take(&mut engine);
    for source in [Button::South, Button::East, Button::North, Button::West] {
        button(&mut engine, 1, source, true, now);
        button(&mut engine, 1, source, true, now);
    }
    assert_eq!(
        take(&mut engine),
        (
            vec![event(1, volume), event(1, mute), event(1, switcher)],
            vec![]
        )
    );
    engine.tick(at(now, 359));
    assert!(take(&mut engine).0.is_empty());
    engine.tick(at(now, 1000));
    engine.tick(at(now, 1001));
    assert_eq!(take(&mut engine).0, [event(1, volume)]);
    button(&mut engine, 1, Button::South, false, at(now, 1150));
    engine.tick(at(now, 1150));
    assert_eq!(take(&mut engine).0, [event(1, volume)]);
    button(&mut engine, 1, Button::West, false, at(now, 1300));
    engine.tick(at(now, 1300));
    assert!(take(&mut engine).0.is_empty());

    button(&mut engine, 1, Button::South, true, at(now, 1400));
    assert_eq!(take(&mut engine).0, [event(1, volume)]);
    focus(&mut engine, GAME, preset.clone());
    take(&mut engine);
    engine.tick(at(now, 1800));
    assert!(take(&mut engine).0.is_empty());
    button(&mut engine, 1, Button::South, false, at(now, 1800));
    button(&mut engine, 1, Button::South, true, at(now, 1800));
    assert_eq!(take(&mut engine).0, [event(2, volume)]);
    engine.configure(InputCommand::ObserveDevice(Some(1)), at(now, 1810));
    engine.tick(at(now, 2300));
    assert!(take(&mut engine).0.is_empty());

    engine.configure(InputCommand::ObserveDevice(None), at(now, 2310));
    focus(&mut engine, UI, preset);
    take(&mut engine);
    button(&mut engine, 1, Button::South, false, at(now, 2310));
    button(&mut engine, 1, Button::South, true, at(now, 2310));
    assert_eq!(
        take(&mut engine).0,
        [InputEvent::Navigate {
            generation: 3,
            action: Navigation::Confirm,
            pressed: true
        }]
    );
}

#[test]
fn scroll_resets_fractional_motion_when_source_changes() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    attach(&mut engine, 2, vec![], [0.0; 6], now);
    let preset = Preset {
        left_stick: StickConfig {
            speed: 30.0,
            ..StickConfig::for_mode(StickMode::Scroll)
        },
        ..Preset::desktop()
    };
    focus(&mut engine, GAME, preset);
    engine.tick(now);
    axis(&mut engine, 1, Axis::LeftX, 1.0, now);
    engine.tick(at(now, 30));
    assert!(take(&mut engine).1.is_empty());

    axis(&mut engine, 1, Axis::LeftX, 0.0, at(now, 31));
    axis(&mut engine, 2, Axis::LeftX, 1.0, at(now, 31));
    engine.tick(at(now, 60));
    assert!(take(&mut engine).1.is_empty());
    engine.tick(at(now, 90));
    assert_eq!(take(&mut engine).1, [OutputEvent::Scroll(1, 0)]);
}

#[test]
fn analog_fn_pressed_while_asleep_requires_full_release() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    let preset = Preset {
        fn_button: Some(Button::LeftTrigger),
        fn_bindings: [(Button::South, Binding::Key { key: Key::F2 })].into(),
        ..Preset::desktop()
    };
    focus(&mut engine, GAME, preset);
    engine.configure(InputCommand::SetMainAwake(false), now);
    axis(&mut engine, 1, Axis::LeftTrigger, 0.8, now);
    engine.configure(InputCommand::SetMainAwake(true), now);
    axis(&mut engine, 1, Axis::LeftTrigger, 0.9, now);
    button(&mut engine, 1, Button::South, true, now);
    button(&mut engine, 1, Button::South, false, now);
    assert_eq!(
        take(&mut engine).1,
        [key(Key::Enter, true), key(Key::Enter, false)]
    );
    axis(&mut engine, 1, Axis::LeftTrigger, 0.0, now);
    axis(&mut engine, 1, Axis::LeftTrigger, 0.8, now);
    button(&mut engine, 1, Button::South, true, now);
    button(&mut engine, 1, Button::South, false, now);
    assert_eq!(
        take(&mut engine).1,
        [key(Key::F2, true), key(Key::F2, false)]
    );
}

#[test]
fn reserves_safety_keys_and_only_consumes_one_home_terminal_action() {
    let base = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], base);
    attach(&mut engine, 2, vec![], [0.0; 6], base);
    focus(&mut engine, GAME, Preset::default());
    let notice = Notice {
        id: "job".into(),
        generation: 9,
        visible_until: at(base, 15),
    };
    engine.configure(
        InputCommand::RecordSidebarBanner {
            changed_at: base,
            banner: SidebarBanner::Visible(std::sync::Arc::new(notice)),
        },
        base,
    );
    button(&mut engine, 1, Button::Home, true, base);
    button(&mut engine, 1, Button::Home, false, at(base, 25));
    button(&mut engine, 2, Button::Home, true, at(base, 45));
    button(&mut engine, 2, Button::Home, false, at(base, 60));
    engine.tick(at(base, 255));
    assert_eq!(home(&mut engine), [HomeAction::ShowHome]);

    button(&mut engine, 1, Button::Home, true, at(base, 300));
    button(&mut engine, 1, Button::Home, false, at(base, 320));
    button(&mut engine, 1, Button::Home, true, at(base, 500));
    button(&mut engine, 1, Button::Home, false, at(base, 540));
    engine.tick(at(base, 550));
    assert_eq!(home(&mut engine), [HomeAction::PreviousTask]);

    button(&mut engine, 1, Button::Home, true, at(base, 600));
    engine.tick(at(base, 1120));
    button(&mut engine, 1, Button::Home, false, at(base, 1130));
    assert_eq!(home(&mut engine), [HomeAction::ToggleSwitcher]);
    button(&mut engine, 1, Button::QuickAccess, true, at(base, 1200));
    button(&mut engine, 1, Button::QuickAccess, false, at(base, 1210));
    let (events, output) = take(&mut engine);
    assert!(output.is_empty());
    assert!(matches!(
        events.as_slice(),
            [InputEvent::SidebarGesture {
                press: SidebarPress {
                    generation: 1,
                    gesture: 0, // numbered only when the worker actually delivers it
                    lease: Some(lease),
                    control: Some(SystemControl::Button(Button::QuickAccess)),
                    pressed_at: None,
                    source: SidebarSource::QuickAccess { device: 1 },
                    banner: SidebarBanner::Unknown
                },
                fn_held: false
            }] if lease.current()
    ));
}

#[test]
fn home_tap_settles_before_a_press_at_the_double_click_deadline() {
    let base = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], base);
    focus(&mut engine, GAME, Preset::default());
    button(&mut engine, 1, Button::Home, true, base);
    button(&mut engine, 1, Button::Home, false, at(base, 25));
    engine.tick(at(base, 254));
    assert!(home(&mut engine).is_empty());

    // The new press belongs to a separate tap even before the timer runs.
    button(&mut engine, 1, Button::Home, true, at(base, 255));
    assert_eq!(home(&mut engine), [HomeAction::ShowHome]);
    button(&mut engine, 1, Button::Home, false, at(base, 285));
    engine.tick(at(base, 515));
    assert_eq!(home(&mut engine), [HomeAction::ShowHome]);
}

#[test]
fn home_release_before_hold_is_a_single_tap_even_without_double_click() {
    let start = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], start);
    focus(&mut engine, GAME, Preset::default());
    engine.configure(InputCommand::SetDoubleClick(false), start);
    button(&mut engine, 1, Button::Home, true, start);
    button(&mut engine, 1, Button::Home, false, at(start, 399));
    assert_eq!(home(&mut engine), [HomeAction::ShowHome]);
    engine.tick(at(start, 700));
    assert!(home(&mut engine).is_empty());
}

#[test]
fn home_hold_wins_at_the_deadline_even_on_the_second_press() {
    let cases = [(false, false), (false, true), (true, false), (true, true)];
    for (second_press, timer_first) in cases {
        let base = Instant::now();
        let mut engine = Engine::default();
        attach(&mut engine, 1, vec![], [0.0; 6], base);
        focus(&mut engine, GAME, Preset::default());
        engine.configure(
            InputCommand::RecordSidebarBanner {
                changed_at: base,
                banner: SidebarBanner::Visible(std::sync::Arc::new(Notice {
                    id: "job".into(),
                    generation: 1,
                    visible_until: at(base, 1000),
                })),
            },
            base,
        );
        let pressed_at = if second_press {
            button(&mut engine, 1, Button::Home, true, base);
            button(&mut engine, 1, Button::Home, false, at(base, 25));
            at(base, 200)
        } else {
            base
        };
        button(&mut engine, 1, Button::Home, true, pressed_at);
        button(&mut engine, 1, Button::Home, true, at(pressed_at, 260));
        engine.tick(at(pressed_at, 399));
        assert!(home(&mut engine).is_empty());

        let deadline = at(pressed_at, 400);
        if timer_first {
            engine.tick(deadline);
            assert_eq!(home(&mut engine), [HomeAction::ToggleSwitcher]);
        }
        button(&mut engine, 1, Button::Home, false, deadline);
        if !timer_first {
            assert_eq!(home(&mut engine), [HomeAction::ToggleSwitcher]);
        }
        engine.tick(at(pressed_at, 800));
        assert!(home(&mut engine).is_empty());
    }
}

#[test]
fn home_resynchronization_cancels_a_hold_and_requires_a_fresh_press() {
    let base = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], base);
    focus(&mut engine, GAME, Preset::default());
    button(&mut engine, 1, Button::Home, true, base);
    engine.physical(
        PhysicalEvent::Resynchronized {
            device: 1,
            held: vec![Button::Home],
            axes: [0.0; 6],
        },
        at(base, 300),
    );
    engine.tick(at(base, 520));
    button(&mut engine, 1, Button::Home, false, at(base, 521));
    assert!(home(&mut engine).is_empty());

    button(&mut engine, 1, Button::Home, true, at(base, 550));
    button(&mut engine, 1, Button::Home, false, at(base, 575));
    engine.tick(at(base, 805));
    assert_eq!(home(&mut engine), [HomeAction::ShowHome]);
}

#[test]
fn notification_replacement_keeps_home_but_device_loss_cancels_it() {
    let base = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], base);
    focus(&mut engine, GAME, Preset::default());
    let mut notice = Notice {
        id: "job".into(),
        generation: 1,
        visible_until: at(base, 1000),
    };
    engine.configure(
        InputCommand::RecordSidebarBanner {
            changed_at: base,
            banner: SidebarBanner::Visible(std::sync::Arc::new(notice.clone())),
        },
        base,
    );
    button(&mut engine, 1, Button::Home, true, base);
    notice.generation = 2;
    engine.configure(
        InputCommand::RecordSidebarBanner {
            changed_at: at(base, 10),
            banner: SidebarBanner::Visible(std::sync::Arc::new(notice)),
        },
        at(base, 10),
    );
    button(&mut engine, 1, Button::Home, false, at(base, 25));
    engine.tick(at(base, 255));
    assert_eq!(home(&mut engine), [HomeAction::ShowHome]);
    button(&mut engine, 1, Button::Home, true, at(base, 260));
    button(&mut engine, 1, Button::Home, false, at(base, 270));
    engine.physical(PhysicalEvent::Disconnect { device: 1 }, at(base, 500));
    engine.tick(at(base, 500));
    assert!(home(&mut engine).is_empty());
}

#[test]
fn source_reference_counts_and_128_focus_handoffs_release_once() {
    let base = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], base);
    attach(&mut engine, 2, vec![], [0.0; 6], base);
    focus(&mut engine, GAME, Preset::default());
    take(&mut engine);
    for index in 0..128 {
        let generation = engine.generation + 1;
        button(&mut engine, 1, Button::LeftShoulder, true, base);
        button(&mut engine, 1, Button::RightShoulder, true, base);
        button(&mut engine, 2, Button::LeftShoulder, true, base);
        assert_eq!(take(&mut engine).1, [mouse(true)], "switch {index}");
        assert!(engine.begin_focus(generation));
        button(&mut engine, 1, Button::South, true, base);
        engine
            .confirm_focus(generation - 1, GAME, Preset::default(), None)
            .unwrap();
        assert_eq!(engine.target, Target::Disabled);
        engine
            .confirm_focus(
                generation,
                Target::Game {
                    window: 11 + index % 2,
                },
                Preset::default(),
                None,
            )
            .unwrap();
        button(&mut engine, 1, Button::LeftShoulder, true, base);
        button(&mut engine, 1, Button::LeftShoulder, false, base);
        button(&mut engine, 1, Button::RightShoulder, false, base);
        button(&mut engine, 2, Button::LeftShoulder, false, base);
        button(&mut engine, 1, Button::South, false, base);
        assert_eq!(take(&mut engine).1, [mouse(false)], "switch {index}");
        button(&mut engine, 1, Button::South, true, base);
        button(&mut engine, 1, Button::South, false, base);
        assert_eq!(
            take(&mut engine).1,
            [key(Key::Enter, true), key(Key::Enter, false)]
        );
    }
}

#[test]
fn held_axis_rearms_at_calibrated_deadzone_and_active_trigger_uses_hysteresis() {
    let base = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], base);
    focus(&mut engine, GAME, Preset::default());
    axis(&mut engine, 1, Axis::LeftX, 0.8, base);
    focus(&mut engine, GAME, Preset::default());
    engine.tick(base);
    axis(&mut engine, 1, Axis::LeftX, 0.6, at(base, 5));
    engine.tick(at(base, 25));
    assert!(take(&mut engine).1.is_empty());
    axis(&mut engine, 1, Axis::LeftX, 0.1, at(base, 30));
    axis(&mut engine, 1, Axis::LeftX, 0.16, at(base, 35));
    engine.tick(at(base, 50));
    assert!(take(&mut engine).1.is_empty());
    axis(&mut engine, 1, Axis::LeftX, 0.7, at(base, 55));
    engine.tick(at(base, 75));
    assert!(matches!(take(&mut engine).1.as_slice(), [OutputEvent::Move(x, 0)] if *x > 0));

    for value in [0.54, 0.56, 0.50, 0.36, 0.35, 0.4] {
        axis(&mut engine, 1, Axis::LeftTrigger, value, at(base, 80));
    }
    assert_eq!(
        take(&mut engine).1,
        [
            OutputEvent::Button(OutputButton::Mouse(MouseButton::Right), true),
            OutputEvent::Button(OutputButton::Mouse(MouseButton::Right), false)
        ]
    );
}

#[test]
fn one_virtual_gamepad_owner_and_disconnect_releases() {
    let base = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], base);
    attach(&mut engine, 2, vec![], [0.0; 6], base);
    focus(&mut engine, GAME, Preset::gamepad());
    button(&mut engine, 1, Button::South, true, base);
    button(&mut engine, 2, Button::East, true, base);
    let south = OutputButton::Gamepad(Button::South);
    let east = OutputButton::Gamepad(Button::East);
    assert_eq!(take(&mut engine).1, [OutputEvent::Button(south, true)]);
    engine.physical(PhysicalEvent::Disconnect { device: 1 }, base);
    button(&mut engine, 1, Button::South, true, base);
    button(&mut engine, 2, Button::East, false, base);
    button(&mut engine, 2, Button::East, true, base);
    assert_eq!(
        take(&mut engine).1,
        [
            OutputEvent::Button(south, false),
            OutputEvent::Button(east, true)
        ]
    );
}

#[test]
fn button_chords_keep_shared_keys_and_release_in_reverse_across_layers() {
    let now = Instant::now();
    for mapped in [false, true] {
        let mut preset = if mapped {
            Preset::mapped_xbox()
        } else {
            Preset::desktop()
        };
        let keys = [
            Key::Control,
            Key::Shift,
            Key::Alt,
            Key::A,
            Key::B,
            Key::C,
            Key::D,
            Key::S,
        ];
        assert_eq!(keys.len(), Preset::MAX_CHORD_KEYS);
        preset.bindings.insert(
            Button::West,
            Binding::Chord {
                keys: vec![Key::Control, Key::W],
            },
        );
        preset.fn_bindings.insert(
            Button::East,
            Binding::Chord {
                keys: keys.to_vec(),
            },
        );
        preset.fn_bindings.insert(Button::West, Binding::Disabled);
        preset.validate().unwrap();
        let mut engine = Engine::default();
        attach(&mut engine, 1, vec![], [0.; 6], now);
        focus(&mut engine, GAME, preset);
        if mapped {
            engine.set_mapped_sources(Some([1, 2]));
            engine.private_route.request = Some(1);
            engine.set_mapped_active(true);
        }
        take(&mut engine);
        button(&mut engine, 1, Button::West, true, now);
        button(&mut engine, 1, Button::BackLeft, true, now);
        button(&mut engine, 1, Button::East, true, now);
        button(&mut engine, 1, Button::East, true, now);
        button(&mut engine, 1, Button::West, false, now);
        button(&mut engine, 1, Button::BackLeft, false, now);
        button(&mut engine, 1, Button::East, false, now);
        let mut expected = vec![key(Key::Control, true), key(Key::W, true)];
        expected.extend(keys[1..].iter().map(|&k| key(k, true)));
        expected.push(key(Key::W, false));
        expected.extend(keys.into_iter().rev().map(|k| key(k, false)));
        assert_eq!(take(&mut engine).1, expected);
    }
}

#[test]
fn reconnect_snapshot_requires_release_and_chord_releases_in_reverse_order() {
    let base = Instant::now();
    let mut engine = Engine::default();
    let mut preset = Preset::default();
    preset.bindings.insert(
        Button::South,
        Binding::Chord {
            keys: vec![Key::Control, Key::A],
        },
    );
    preset.bindings.insert(
        Button::RightShoulder,
        Binding::Scroll {
            horizontal: 0,
            vertical: 1,
        },
    );
    focus(&mut engine, GAME, preset);
    attach(&mut engine, 9, vec![Button::South], [0.0; 6], base);
    button(&mut engine, 9, Button::South, true, base);
    button(&mut engine, 9, Button::South, false, base);
    assert!(take(&mut engine).1.is_empty());
    button(&mut engine, 9, Button::South, true, base);
    button(&mut engine, 9, Button::RightShoulder, true, base);
    engine.physical(PhysicalEvent::Disconnect { device: 9 }, base);
    assert_eq!(
        take(&mut engine).1,
        [
            key(Key::Control, true),
            key(Key::A, true),
            OutputEvent::Scroll(0, 1),
            key(Key::A, false),
            key(Key::Control, false)
        ]
    );
}

#[test]
fn ui_receives_fixed_navigational_actions_independent_of_game_preset() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.0; 6], now);
    focus(
        &mut engine,
        UI,
        Preset {
            fn_button: Some(Button::RightShoulder),
            fn_bindings: [(Button::South, Binding::Disabled)].into(),
            ..Preset::desktop()
        },
    );
    take(&mut engine);
    let controls = [
        (Button::South, Navigation::Confirm),
        (Button::East, Navigation::Back),
        (Button::North, Navigation::Menu),
        (Button::West, Navigation::Options),
        (Button::LeftShoulder, Navigation::PreviousTab),
        (Button::RightShoulder, Navigation::NextTab),
        (Button::LeftTrigger, Navigation::Top),
        (Button::Select, Navigation::Select),
        (Button::Start, Navigation::Start),
    ];
    for (button_code, action) in controls {
        button(&mut engine, 1, button_code, true, now);
        button(&mut engine, 1, button_code, false, now);
        assert_eq!(
            take(&mut engine),
            (
                vec![
                    InputEvent::Navigate {
                        generation: 1,
                        action,
                        pressed: true
                    },
                    InputEvent::Navigate {
                        generation: 1,
                        action,
                        pressed: false
                    }
                ],
                vec![]
            )
        );
    }
}

#[test]
fn bottom_dark_transition_consumes_even_a_tap_completed_before_the_reply() {
    for quick_release in [true, false] {
        let now = Instant::now();
        let mut engine = Engine::default();
        focus(&mut engine, GAME, Preset::default());
        take(&mut engine);
        let contacts = |sequence, count| InputCommand::BottomContacts {
            generation: 1,
            sequence,
            count,
            editor: None,
        };
        let press = |sequence, pressed| InputCommand::BottomAction {
            generation: 1,
            sequence,
            action: BottomAction::MouseButton {
                button: MouseButton::Left,
                pressed,
            },
        };
        engine.configure(InputCommand::SetBottomState(BottomState::On), now);
        engine.configure(InputCommand::SetBottomTimeout(5), now);
        let dark = at(now, 5000);
        engine.tick(dark);
        assert_eq!(take(&mut engine).0, [InputEvent::BottomIdle]);
        engine.configure(contacts(1, 1), dark);
        engine.configure(press(1, true), dark);
        if quick_release {
            engine.configure(press(1, false), dark);
            engine.configure(contacts(1, 0), dark);
        }
        assert_eq!(take(&mut engine), (vec![], vec![]));
        engine.configure(InputCommand::SetBottomState(BottomState::Off), dark);
        assert_eq!(take(&mut engine).0, [InputEvent::BottomWake { request: 1 }]);
        engine.configure(
            InputCommand::BottomBrightness {
                request: 1,
                restored: true,
            },
            dark,
        );
        engine.configure(press(1, true), dark);
        engine.configure(press(1, false), dark);
        engine.configure(contacts(1, 0), dark);
        assert!(take(&mut engine).1.is_empty());
        engine.configure(contacts(2, 1), dark);
        engine.configure(press(2, true), dark);
        engine.configure(press(2, false), dark);
        assert_eq!(take(&mut engine).1, [mouse(true), mouse(false)]);
    }
}

#[test]
fn bottom_wake_consumes_all_first_group_and_ui_accepts_next_group() {
    let now = Instant::now();
    let mut engine = Engine::default();
    focus(&mut engine, UI, Preset::default());
    take(&mut engine);
    let contacts = |sequence, count| InputCommand::BottomContacts {
        generation: 1,
        sequence,
        count,
        editor: None,
    };
    let shift = |generation, sequence, pressed| InputCommand::BottomAction {
        generation,
        sequence,
        action: BottomAction::Key {
            key: Key::Shift,
            pressed,
        },
    };
    engine.configure(InputCommand::SetBottomState(BottomState::Off), now);
    engine.configure(contacts(1, 1), now);
    assert_eq!(take(&mut engine).0, [InputEvent::BottomWake { request: 1 }]);
    engine.configure(contacts(1, 2), now);
    engine.configure(
        InputCommand::BottomBrightness {
            request: 1,
            restored: true,
        },
        now,
    );
    engine.configure(shift(1, 1, true), now);
    engine.configure(contacts(1, 1), now);
    engine.configure(contacts(1, 0), now);
    engine.configure(shift(1, 1, false), now);
    assert!(take(&mut engine).1.is_empty());
    engine.configure(contacts(2, 1), now);
    engine.configure(shift(1, 2, true), now);
    assert!(matches!(
        &engine.effects[..],
        [Effect::KeyboardOutput {
            key: Key::Shift,
            pressed: true
        }]
    ));
    assert_eq!(take(&mut engine).1, [key(Key::Shift, true)]);
    focus(&mut engine, GAME, Preset::default());
    assert!(engine.effects.iter().any(|effect| matches!(
        effect,
        Effect::KeyboardOutput {
            key: Key::Shift,
            pressed: false
        }
    )));
    assert_eq!(take(&mut engine).1, [key(Key::Shift, false)]);
    engine.configure(shift(1, 2, true), now);
    engine.configure(shift(2, 2, true), now);
    assert!(take(&mut engine).1.is_empty());
}

#[test]
fn calibration_handles_extreme_ranges_and_trigger_polarity() {
    let calibration = AxisCalibration {
        minimum: i32::MIN,
        maximum: i32::MAX,
        center: 0,
        invert: true,
    };
    assert_eq!(calibration.normalize(Axis::LeftX, i32::MIN), 1.0);
    assert_eq!(calibration.normalize(Axis::LeftX, i32::MAX), -1.0);
    assert_eq!(calibration.normalize(Axis::LeftTrigger, i32::MIN), 1.0);
    assert_eq!(calibration.normalize(Axis::LeftTrigger, i32::MAX), 0.0);
}

#[test]
fn worker_acknowledges_stop_after_releasing_output() {
    let (worker, physical, output) = spawn_simulated().unwrap();
    let timeout = Duration::from_secs(2);
    let read = |wanted: &InputEvent| loop {
        if &worker.events.recv_timeout(timeout).unwrap() == wanted {
            break;
        }
    };
    worker
        .send(InputCommand::BeginFocus {
            generation: 1,
            seat_sequence: None,
        })
        .unwrap();
    read(&InputEvent::Stopped { generation: 1 });
    worker
        .send(InputCommand::ConfirmFocus {
            seat_sequence: None,
            generation: 1,
            target: GAME,
            preset: Preset::default(),
            keyboard_capture: None,
        })
        .unwrap();
    read(&InputEvent::FocusReady { generation: 1 });
    let info = DeviceInfo {
        id: 1,
        name: "fixture".into(),
        path: "fixture".into(),
        buttons: vec![Button::South],
        axes: vec![],
    };
    physical
        .send(PhysicalEvent::Connect {
            info: info.clone(),
            held: vec![],
            axes: [0.0; 6],
        })
        .unwrap();
    read(&InputEvent::DeviceAdded(info));
    physical
        .send(PhysicalEvent::Button {
            device: 1,
            button: Button::South,
            pressed: true,
        })
        .unwrap();
    assert_eq!(output.recv_timeout(timeout).unwrap(), key(Key::Enter, true));
    worker
        .send(InputCommand::BeginFocus {
            generation: 2,
            seat_sequence: None,
        })
        .unwrap();
    read(&InputEvent::Stopped { generation: 2 });
    assert_eq!(output.try_recv().unwrap(), key(Key::Enter, false));
    worker.send(InputCommand::Shutdown).unwrap();
    worker.thread.join().unwrap();
}

#[test]
fn ui_repeat_follows_direction_and_stops_on_release_disconnect_and_focus() {
    let t = Instant::now();
    let mut e = Engine::default();
    attach(&mut e, 1, vec![], [0.; 6], t);
    focus(&mut e, UI, Preset::desktop());
    take(&mut e);
    let step = |e: &mut Engine, n: u64| {
        e.repeat_navigation(at(t, n));
        take(e)
            .0
            .into_iter()
            .filter_map(|v| match v {
                InputEvent::Navigate {
                    action,
                    pressed: true,
                    ..
                } => Some(action),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    button(&mut e, 1, Button::Right, true, t);
    assert_eq!(step(&mut e, 0), [Navigation::Right]);
    assert!(step(&mut e, 359).is_empty());
    assert_eq!(step(&mut e, 360), [Navigation::Right]);
    assert_eq!(step(&mut e, 430), [Navigation::Right]);
    assert_eq!(step(&mut e, 1200), [Navigation::Right]);
    assert!(step(&mut e, 1201).is_empty());
    button(&mut e, 1, Button::Up, true, at(t, 1210));
    assert_eq!(step(&mut e, 1210), [Navigation::Up]);
    button(&mut e, 1, Button::Up, false, at(t, 1230));
    assert!(step(&mut e, 1589).is_empty());
    assert_eq!(step(&mut e, 1590), [Navigation::Right]);
    button(&mut e, 1, Button::Right, false, at(t, 1660));
    assert!(step(&mut e, 1660).is_empty());
    button(&mut e, 1, Button::South, true, at(t, 1680));
    assert_eq!(step(&mut e, 2280), [Navigation::Confirm]);
    axis(&mut e, 1, Axis::LeftY, 0.8, at(t, 2300));
    assert_eq!(step(&mut e, 2300), [Navigation::Down]);
    assert_eq!(step(&mut e, 2660), [Navigation::Down]);
    axis(&mut e, 1, Axis::LeftY, -0.8, at(t, 2670));
    assert_eq!(step(&mut e, 2680), [Navigation::Up]);
    assert!(step(&mut e, 2880).is_empty());
    focus(&mut e, UI, Preset::desktop());
    assert!(step(&mut e, 3600).is_empty());
    button(&mut e, 1, Button::Left, true, at(t, 3690));
    assert_eq!(step(&mut e, 3690), [Navigation::Left]);
    e.physical(PhysicalEvent::Disconnect { device: 1 }, at(t, 3700));
    assert!(step(&mut e, 4500).is_empty());
}

#[test]
fn default_xbox_does_not_translate_without_a_lease_and_preserves_reserved_buttons() {
    let t = Instant::now();
    let mut e = Engine::default();
    attach(&mut e, 1, vec![], [0.; 6], t);
    focus(&mut e, GAME, Preset::mapped_xbox());
    assert!(Preset::mapped_xbox().validate().is_ok());
    take(&mut e);
    for &b in Button::ALL.iter().filter(|b| !b.reserved()) {
        button(&mut e, 1, b, true, t);
        button(&mut e, 1, b, false, t);
    }
    axis(&mut e, 1, Axis::LeftX, 1., t);
    e.tick(t);
    e.tick(at(t, 500));
    e.repeat_navigation(at(t, 500));
    assert_eq!(take(&mut e), (vec![], vec![]));
    button(&mut e, 1, Button::QuickAccess, true, at(t, 510));
    button(&mut e, 1, Button::QuickAccess, false, at(t, 520));
    assert!(matches!(
        &take(&mut e).0[..],
        [InputEvent::QuickAccess { .. }]
    ));
}

#[test]
fn paired_loss_retires_unsettled_shortcuts_but_keeps_external_edges() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach_at(&mut engine, 1, "inputplumber:xb360", vec![], [0.; 6], now);
    attach_at(
        &mut engine,
        2,
        "inputplumber:keyboard",
        vec![],
        [0.; 6],
        now,
    );
    attach(&mut engine, 3, vec![], [0.; 6], now);
    focus(&mut engine, GAME, with_keyboard(Preset::mapped_xbox()));
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(1);
    engine.set_mapped_active(true);
    take(&mut engine);
    button(&mut engine, 2, Button::BackLeft, true, now);
    button(&mut engine, 1, Button::Up, true, now);
    button(&mut engine, 2, Button::QuickAccess, true, now);
    let mut batch = vec![
        Ok(PhysicalEvent::Button {
            device: 3,
            button: Button::QuickAccess,
            pressed: true,
        }),
        Ok(PhysicalEvent::Resynchronized {
            device: 2,
            held: vec![Button::BackLeft, Button::QuickAccess],
            axes: [0.; 6],
        }),
        Ok(PhysicalEvent::Button {
            device: 3,
            button: Button::QuickAccess,
            pressed: false,
        }),
    ];
    assert!(engine.recover_managed_pair(2, &mut batch, None));
    for event in batch {
        engine.physical(event.unwrap(), now);
    }
    button(&mut engine, 2, Button::QuickAccess, false, now);
    assert!(matches!(
        &take(&mut engine).0[..],
        [InputEvent::QuickAccess { .. }]
    ));
    assert!(!engine.private_gamepad_released());
    button(&mut engine, 2, Button::BackLeft, false, now);
    assert!(engine.wants_private_gamepad());
    assert!(!engine.private_gamepad_released());
    button(&mut engine, 1, Button::Up, false, now);
    assert!(engine.private_gamepad_released());
    assert!(take(&mut engine).0.is_empty());
    button(&mut engine, 3, Button::BackLeft, true, now);
    button(&mut engine, 3, Button::Up, true, now);
    engine.recover_managed_pair(2, &mut vec![], None);
    // An unverified external controller cannot issue a mapped shortcut.
    assert_eq!(take(&mut engine), (vec![], vec![]));
}

#[test]
fn private_xbox_gate_closes_before_a_same_batch_fn_shortcut_and_waits_for_release() {
    let now = Instant::now();
    let mut engine = Engine::default();
    let keyboard = 1;
    let xbox = 2;
    attach_at(
        &mut engine,
        keyboard,
        "inputplumber:keyboard",
        vec![],
        [0.; 6],
        now,
    );
    attach_at(
        &mut engine,
        xbox,
        "inputplumber:xb360",
        vec![],
        [0.; 6],
        now,
    );
    focus(&mut engine, GAME, with_keyboard(Preset::mapped_xbox()));
    engine.set_mapped_sources(Some([xbox, keyboard]));
    engine.private_route.request = Some(1);
    engine.set_mapped_active(true);
    take(&mut engine);
    assert!(engine.wants_private_gamepad());
    assert!(engine.private_gamepad_released());
    button(&mut engine, keyboard, Button::BackLeft, true, now);
    assert!(engine.wants_private_gamepad());
    button(&mut engine, xbox, Button::Up, true, now);
    assert!(!engine.wants_private_gamepad());
    assert!(take(&mut engine).0.contains(&InputEvent::MappedSystem {
        request: 1,
        generation: 1,
        action: SystemAction::ToggleKeyboard,
    }));
    assert!(engine.keyboard_capture(1, 1));
    button(&mut engine, keyboard, Button::BackLeft, false, now);
    assert!(engine.keyboard_capture(1, 0));
    assert!(engine.wants_private_gamepad());
    assert!(!engine.private_gamepad_released());
    button(&mut engine, xbox, Button::Up, false, now);
    assert!(engine.private_gamepad_released());
}

#[test]
fn overlay_chords_are_scoped_to_an_awake_confirmed_target() {
    let mut engine = Engine::default();
    let now = Instant::now();
    let chord = |generation| InputCommand::TouchKey {
        generation,
        key: Key::A,
        ctrl: true,
        shift: true,
        alt: false,
    };
    for target in [UI, Target::Game { window: 85 }] {
        focus(&mut engine, target, Preset::desktop());
        let epoch = engine.generation;
        take(&mut engine);
        engine.configure(chord(epoch - 1), now);
        assert!(take(&mut engine).1.is_empty());
        engine.configure(chord(epoch), now);
        assert_eq!(
            engine
                .effects
                .iter()
                .filter(|effect| matches!(effect, Effect::KeyboardOutput { .. }))
                .count(),
            6
        );
        assert_eq!(
            take(&mut engine).1,
            [
                key(Key::Control, true),
                key(Key::Shift, true),
                key(Key::A, true),
                key(Key::A, false),
                key(Key::Shift, false),
                key(Key::Control, false)
            ]
        );
        engine.configure(InputCommand::SetMainAwake(false), now);
        take(&mut engine);
        engine.configure(chord(epoch), now);
        assert!(take(&mut engine).1.is_empty());
        engine.configure(InputCommand::SetMainAwake(true), now);
    }
}

#[test]
fn configured_shortcut_uses_paired_nodes_in_each_mode_and_fixed_ui_navigation() {
    for action in [SystemAction::ToggleKeyboard, SystemAction::RemoteInput] {
        paired_shortcut(action);
    }
}

fn paired_shortcut(action: SystemAction) {
    let now = Instant::now();
    for (target, preset) in [
        (GAME, Preset::desktop()),
        (GAME, Preset::gamepad()),
        (GAME, Preset::mapped_xbox()),
        (
            UI,
            Preset {
                fn_button: Some(Button::South),
                ..Preset::desktop()
            },
        ),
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
        assert!(preset.validate().is_ok());
        let mut preset = preset;
        preset
            .fn_bindings
            .insert(Button::Up, Binding::System { action });
        focus(&mut engine, target, preset);
        let shortcut = if engine.mapped_mode() {
            engine.set_mapped_sources(Some([2, 1]));
            engine.private_route.request = Some(1);
            engine.set_mapped_active(true);
            InputEvent::MappedSystem {
                request: 1,
                generation: 1,
                action,
            }
        } else {
            InputEvent::System {
                generation: 1,
                action,
            }
        };
        take(&mut engine);

        // A remains ordinary UI navigation even when it is the game's modifier.
        if target == UI {
            button(&mut engine, 2, Button::South, true, now);
            button(&mut engine, 2, Button::South, false, now);
            assert!(take(&mut engine).0.contains(&InputEvent::Navigate {
                generation: 1,
                action: Navigation::Confirm,
                pressed: true,
            }));
        }
        button(&mut engine, 1, Button::BackLeft, true, now);
        button(&mut engine, 3, Button::Up, true, now);
        assert!(!take(&mut engine).0.contains(&shortcut));
        button(&mut engine, 3, Button::Up, false, now);
        take(&mut engine);
        button(&mut engine, 2, Button::Up, true, now);
        engine.repeat_navigation(at(now, 800));
        assert_eq!(take(&mut engine), (vec![shortcut], vec![]));
    }
}

#[test]
fn capture_flushes_game_outputs_and_gates_held_controls_in_both_directions() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, Preset::gamepad());
    take(&mut engine);
    button(&mut engine, 1, Button::South, true, now);
    axis(&mut engine, 1, Axis::LeftX, 1., now);
    assert_eq!(
        take(&mut engine).1,
        [
            OutputEvent::Button(OutputButton::Gamepad(Button::South), true),
            OutputEvent::Axis(Axis::LeftX, 1.0),
        ]
    );
    assert!(engine.keyboard_capture(1, 42));
    assert_eq!(engine.target, GAME);
    assert_eq!(
        take(&mut engine).1,
        [
            OutputEvent::Button(OutputButton::Gamepad(Button::South), false),
            OutputEvent::Axis(Axis::LeftX, 0.0),
        ]
    );
    button(&mut engine, 1, Button::South, false, now);
    axis(&mut engine, 1, Axis::LeftX, 0.8, now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    axis(&mut engine, 1, Axis::LeftX, 0., now);
    axis(&mut engine, 1, Axis::LeftY, 1., now);
    button(&mut engine, 1, Button::South, true, now);
    axis(&mut engine, 1, Axis::LeftTrigger, 1., now);
    let nav = |action, pressed| InputEvent::KeyboardPad {
        generation: 1,
        token: 42,
        action,
        pressed,
    };
    assert_eq!(
        take(&mut engine),
        (
            vec![
                nav(Navigation::Down, true),
                nav(Navigation::Confirm, true),
                nav(Navigation::Top, true)
            ],
            vec![]
        )
    );
    assert!(engine.keyboard_capture(1, 0));
    assert_eq!(
        take(&mut engine).0,
        [
            nav(Navigation::Top, false),
            nav(Navigation::Confirm, false),
            nav(Navigation::Down, false)
        ]
    );
    assert!(!engine.keyboard_capture(1, 42));
    button(&mut engine, 1, Button::South, false, now);
    axis(&mut engine, 1, Axis::LeftY, 0.8, now);
    axis(&mut engine, 1, Axis::LeftTrigger, 0.9, now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    axis(&mut engine, 1, Axis::LeftY, 0., now);
    axis(&mut engine, 1, Axis::LeftTrigger, 0., now);
    button(&mut engine, 1, Button::South, true, now);
    assert_eq!(
        take(&mut engine).1,
        [OutputEvent::Button(
            OutputButton::Gamepad(Button::South),
            true
        )]
    );
}

#[test]
fn capture_repeats_only_editing_keys_and_routes_globals_shortcut_and_reset() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, with_keyboard(Preset::mapped_xbox()));
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(1);
    assert!(engine.keyboard_capture(1, 54));
    take(&mut engine);
    let nav = |action, pressed| InputEvent::KeyboardPad {
        generation: 1,
        token: 54,
        action,
        pressed,
    };
    for (source, action) in [
        (Button::West, Navigation::Options),
        (Button::LeftShoulder, Navigation::PreviousTab),
        (Button::RightShoulder, Navigation::NextTab),
        (Button::RightTrigger, Navigation::RightTrigger),
        (Button::LeftTrigger, Navigation::Top),
        (Button::Select, Navigation::Select),
        (Button::Start, Navigation::Start),
    ] {
        button(&mut engine, 1, source, true, now);
        assert_eq!(take(&mut engine).0, [nav(action, true)]);
    }
    engine.repeat_navigation(at(now, 359));
    assert!(take(&mut engine).0.is_empty());
    engine.repeat_navigation(at(now, 360));
    assert_eq!(
        take(&mut engine).0,
        [
            nav(Navigation::Options, true),
            nav(Navigation::PreviousTab, true),
            nav(Navigation::NextTab, true)
        ]
    );
    button(&mut engine, 1, Button::BackLeft, true, at(now, 361));
    button(&mut engine, 1, Button::Up, true, at(now, 361));
    button(&mut engine, 1, Button::QuickAccess, true, at(now, 362));
    button(&mut engine, 1, Button::QuickAccess, false, at(now, 363));
    assert_eq!(
        take(&mut engine).0,
        [
            InputEvent::MappedSystem {
                request: 1,
                generation: 1,
                action: SystemAction::ToggleKeyboard
            },
            InputEvent::QuickAccess {
                generation: 1,
                fn_held: true
            },
        ]
    );
    engine.physical(PhysicalEvent::Disconnect { device: 1 }, at(now, 364));
    let events = take(&mut engine).0;
    assert!(events.contains(&nav(Navigation::Top, false)));
    assert!(events.contains(&nav(Navigation::Select, false)));
    assert!(events.contains(&nav(Navigation::Start, false)));
    assert!(events.contains(&InputEvent::KeyboardPadReset {
        generation: 1,
        token: 54
    }));
    assert!(!engine.keyboard_captured());
    assert!(engine.begin_focus(2));
    assert!(!engine.keyboard_capture(1, 55));
    assert!(!engine.keyboard_capture(2, 55));
}

#[test]
fn bottom_editor_keys_require_a_live_target_and_an_accepted_touch_sequence() {
    let now = Instant::now();
    let mut engine = Engine::default();
    let key = |generation, sequence, token| InputCommand::BottomEditorKey {
        generation,
        sequence,
        token,
        key: Key::A,
        ctrl: true,
        alt: false,
        shift: true,
    };
    let contacts = |generation, sequence, count| InputCommand::BottomContacts {
        generation,
        sequence,
        count,
        editor: None,
    };
    focus(&mut engine, UI, Preset::desktop());
    engine.configure(InputCommand::SetBottomState(BottomState::On), now);
    take(&mut engine);
    engine.configure(key(1, 1, 15), now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    engine.configure(
        InputCommand::BottomContacts {
            generation: 1,
            sequence: 1,
            count: 1,
            editor: Some(15),
        },
        now,
    );
    engine.configure(contacts(1, 1, 0), now);
    engine.configure(key(1, 1, 15), now);
    assert_eq!(
        take(&mut engine),
        (
            vec![
                InputEvent::BottomEditorContact {
                    generation: 1,
                    token: 15,
                    sequence: 1
                },
                InputEvent::BottomEditorKey {
                    generation: 1,
                    sequence: 1,
                    token: 15,
                    key: Key::A,
                    ctrl: true,
                    alt: false,
                    shift: true,
                }
            ],
            vec![]
        )
    );
    focus(&mut engine, GAME, Preset::mapped_xbox());
    take(&mut engine);
    engine.configure(contacts(2, 2, 1), now);
    engine.configure(key(1, 1, 15), now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
    for token in [0, 16] {
        engine.configure(key(2, 2, token), now);
        assert_eq!(
            take(&mut engine),
            (
                vec![InputEvent::BottomEditorKey {
                    generation: 2,
                    sequence: 2,
                    token,
                    key: Key::A,
                    ctrl: true,
                    alt: false,
                    shift: true,
                }],
                vec![]
            )
        );
    }
    assert!(engine.begin_focus(3));
    engine.configure(contacts(3, 3, 1), now);
    engine.configure(key(3, 3, 0), now);
    assert_eq!(take(&mut engine), (vec![], vec![]));
}

#[test]
fn shortcut_pauses_controller_output_until_capture_or_a_bounded_timeout() {
    let now = Instant::now();
    let mut engine = Engine::default();
    attach(&mut engine, 1, vec![], [0.; 6], now);
    focus(&mut engine, GAME, with_keyboard(Preset::desktop()));
    take(&mut engine);
    button(&mut engine, 1, Button::BackLeft, true, now);
    button(&mut engine, 1, Button::Up, true, now);
    button(&mut engine, 1, Button::BackLeft, false, now);
    button(&mut engine, 1, Button::Up, false, now);
    button(&mut engine, 1, Button::South, true, now);
    axis(&mut engine, 1, Axis::LeftX, 1., now);
    button(&mut engine, 1, Button::QuickAccess, true, now);
    button(&mut engine, 1, Button::QuickAccess, false, now);
    engine.tick(at(now, 499));
    assert_eq!(
        take(&mut engine),
        (
            vec![
                InputEvent::System {
                    generation: 1,
                    action: SystemAction::ToggleKeyboard
                },
                InputEvent::QuickAccess {
                    generation: 1,
                    fn_held: false
                },
            ],
            vec![]
        )
    );
    engine.tick(at(now, 500));
    engine.tick(at(now, 510));
    assert_eq!(take(&mut engine), (vec![], vec![]));
    button(&mut engine, 1, Button::South, false, at(now, 511));
    axis(&mut engine, 1, Axis::LeftX, 0., at(now, 511));
    button(&mut engine, 1, Button::South, true, at(now, 512));
    assert_eq!(take(&mut engine).1, [key(Key::Enter, true)]);
}

#[cfg(target_os = "linux")]
mod native;
#[cfg(target_os = "linux")]
mod replay;
mod routing;
