use super::*;

pub(crate) fn reconnect(engine: &mut Engine, device: u64, now: Instant) {
    let path = if device == 1 {
        "inputplumber:xb360"
    } else {
        "inputplumber:keyboard"
    };
    engine.physical(PhysicalEvent::Disconnect { device }, now);
    attach_at(engine, device, path, vec![], [0.; 6], now);
}

pub(crate) fn handheld(now: Instant, target: Target, preset: Preset) -> Engine {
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
    focus(&mut engine, target, preset);
    engine.configure(
        InputCommand::RecordSidebarBanner {
            changed_at: now,
            banner: SidebarBanner::None,
        },
        now,
    );
    engine.effects.clear();
    engine
}

#[test]
fn paired_resync_cancels_sidebar_before_the_old_release() {
    let now = Instant::now();
    let mut engine = handheld(now, UI, Preset::desktop());
    engine.physical(
        PhysicalEvent::Timed {
            device: 2,
            at: at(now, 1),
            sample: DeviceSample::Button {
                button: Button::QuickAccess,
                pressed: true,
            },
        },
        at(now, 1),
    );
    engine.physical(
        PhysicalEvent::Resynchronized {
            device: 1,
            held: vec![],
            axes: [0.; 6],
        },
        at(now, 2),
    );
    button(&mut engine, 2, Button::QuickAccess, false, at(now, 3));
    assert!(take(&mut engine).0.is_empty());
}

pub(crate) fn quick(engine: &mut Engine, pressed: bool, us: u64, at: Instant, now: Instant) {
    engine.physical(
        PhysicalEvent::QuickEdge {
            device: 2,
            at,
            stamp: Duration::from_micros(us),
            pressed,
        },
        now,
    );
}

pub(crate) fn timed(engine: &mut Engine, device: u64, button: Button, pressed: bool, now: Instant) {
    engine.physical(
        PhysicalEvent::Timed {
            device,
            at: now,
            sample: DeviceSample::Button { button, pressed },
        },
        now,
    );
}

#[test]
fn exact_hold_uses_evdev_microseconds_even_across_clock_samples() {
    let now = Instant::now();
    for keys in [SystemKeys::PocketDs, SystemKeys::Odin3, SystemKeys::Generic] {
        for us in [399_000, 399_999, 400_000, 400_001, 401_000] {
            let mut engine = handheld(now, UI, Preset::desktop());
            engine.keys = keys;
            // Deliberately bias the two independent conversions in opposite directions.
            let skew = if us < 400_000 { 20 } else { -20 };
            quick(&mut engine, true, 1, now, now);
            let release = now + Duration::from_micros((us as i64 + skew) as u64);
            engine.tick_timeouts(at(now, 500));
            engine.settle_quick(2, Duration::from_micros(399_000), at(now, 500));
            assert!(engine.next_tick(at(now, 500)) > Duration::ZERO);
            assert!(take(&mut engine).0.is_empty());
            quick(&mut engine, false, us + 1, release, at(now, 500));
            let events = take(&mut engine).0;
            if keys.quick_hold() && us >= 400_000 {
                assert!(matches!(&events[..], [InputEvent::Screenshot(press)]
                    if press.source == ScreenshotSource::Chassis && press.pressed_at == now
                        && press.due_at() == at(now, 400)));
            } else {
                assert!(
                    matches!(&events[..], [InputEvent::SidebarGesture { press, .. }]
                    if press.banner == SidebarBanner::None && press.pressed_at == Some(now))
                );
            }
        }
    }
}

#[test]
fn deadline_waits_for_source_coverage_and_ends_once_despite_untimed_release() {
    let now = Instant::now();
    let mut engine = handheld(now, UI, Preset::desktop());
    engine.keys = SystemKeys::Odin3;
    quick(&mut engine, true, 10, now, now);
    assert_eq!(
        engine.next_tick(now),
        SystemKeys::HOLD + DEVICE_PRESS_WINDOW
    );
    engine.settle_quick(1, Duration::from_secs(1), at(now, 500));
    engine.settle_quick(2, Duration::from_micros(400_009), at(now, 500));
    assert!(take(&mut engine).0.is_empty());
    engine.settle_quick(2, Duration::from_micros(400_010), at(now, 500));
    engine.settle_quick(2, Duration::from_secs(1), at(now, 900));
    button(&mut engine, 2, Button::QuickAccess, false, at(now, 999));
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::Screenshot(_)]
    ));
    quick(&mut engine, true, 1_000_000, at(now, 1000), at(now, 1000));
    quick(&mut engine, false, 999_999, at(now, 1001), at(now, 1001));
    quick(&mut engine, true, 1_100_000, at(now, 1100), at(now, 1100));
    button(&mut engine, 2, Button::QuickAccess, false, at(now, 1200));
    button(&mut engine, 2, Button::QuickAccess, true, at(now, 1300));
    quick(&mut engine, false, 2_000_000, at(now, 2000), at(now, 2000));
    assert!(take(&mut engine).0.is_empty());
}

#[test]
fn chassis_defaults_are_scoped_and_explicit_extra_cannot_fall_back() {
    let now = Instant::now();
    for keys in [SystemKeys::PocketDs, SystemKeys::Odin3, SystemKeys::Generic] {
        let mut engine = handheld(now, UI, Preset::desktop());
        engine.keys = keys;
        attach(&mut engine, 3, vec![], [0.; 6], now);
        take(&mut engine);
        for id in [3, 1, 2] {
            timed(&mut engine, id, Button::Extra, true, now);
            timed(&mut engine, id, Button::Extra, true, now);
            timed(&mut engine, id, Button::Extra, false, now);
            assert_eq!(
                take(&mut engine).0.len(),
                usize::from(id == 2 && keys == SystemKeys::PocketDs)
            );
        }
        timed(&mut engine, 3, Button::QuickAccess, true, now);
        timed(&mut engine, 3, Button::QuickAccess, false, at(now, 500));
        assert!(matches!(
            take(&mut engine).0.as_slice(),
            [InputEvent::SidebarGesture { .. }]
        ));
    }
    for binding in [
        None,
        Some(Binding::Disabled),
        Some(Binding::System {
            action: SystemAction::Screenshot,
        }),
    ] {
        let mut preset = Preset::desktop();
        if let Some(binding) = &binding {
            preset.bindings.insert(Button::Extra, binding.clone());
        }
        preset.fn_bindings.insert(Button::Extra, Binding::Disabled);
        let mut engine = handheld(now, GAME, preset);
        engine.keys = SystemKeys::PocketDs;
        timed(&mut engine, 2, Button::Extra, true, now);
        timed(&mut engine, 2, Button::Extra, false, now);
        let events = take(&mut engine).0;
        match binding {
            None => assert!(
                matches!(&events[..],[InputEvent::Screenshot(p)] if p.source == ScreenshotSource::Chassis)
            ),
            Some(Binding::Disabled) => assert!(events.is_empty()),
            _ => assert!(
                matches!(&events[..],[InputEvent::Screenshot(p)] if p.source == ScreenshotSource::Layout)
            ),
        }
        button(&mut engine, 2, Button::BackLeft, true, now);
        timed(&mut engine, 2, Button::Extra, true, now);
        button(&mut engine, 2, Button::BackLeft, false, now);
        timed(&mut engine, 2, Button::Extra, false, now);
        assert!(take(&mut engine).0.is_empty());
    }
}

#[test]
fn keyboard_uses_chassis_policy_instead_of_game_fn_and_keeps_physical_hold() {
    let now = Instant::now();
    let mut preset = Preset::desktop();
    preset.fn_button = Some(Button::Extra);
    let mut engine = handheld(now, GAME, preset);
    engine.keys = SystemKeys::PocketDs;
    timed(&mut engine, 2, Button::Extra, true, now);
    timed(&mut engine, 2, Button::Extra, false, now);
    assert!(take(&mut engine).0.is_empty());
    quick(&mut engine, true, 0, now, now);
    assert!(engine.keyboard_capture(1, 2));
    take(&mut engine);
    let fresh = Instant::now();
    timed(&mut engine, 2, Button::Extra, true, fresh);
    timed(&mut engine, 2, Button::Extra, false, fresh);
    quick(&mut engine, false, 400_000, at(now, 400), at(now, 400));
    assert!(matches!(
        take(&mut engine).0.as_slice(),
        [InputEvent::Screenshot(_), InputEvent::Screenshot(_)]
    ));
}

#[test]
fn calibration_consumes_long_but_keeps_short_and_dark_or_new_epoch_cancels() {
    let now = Instant::now();
    let mut engine = handheld(now, UI, Preset::desktop());
    engine.keys = SystemKeys::PocketDs;
    engine.configure(InputCommand::ObserveDevice(Some(1)), now);
    timed(&mut engine, 2, Button::Extra, true, now);
    quick(&mut engine, true, 0, now, now);
    quick(&mut engine, false, 400_000, at(now, 400), at(now, 400));
    assert!(!take(&mut engine).0.iter().any(|e| matches!(
        e,
        InputEvent::Screenshot(_) | InputEvent::SidebarGesture { .. }
    )));
    quick(&mut engine, true, 500_000, at(now, 500), at(now, 500));
    quick(&mut engine, false, 600_000, at(now, 600), at(now, 600));
    assert!(take(&mut engine)
        .0
        .iter()
        .any(|e| matches!(e, InputEvent::SidebarGesture { .. })));
    engine.configure(InputCommand::ObserveDevice(None), now);
    for dark in [true, false] {
        quick(&mut engine, true, 700_000, at(now, 700), at(now, 700));
        if dark {
            engine.configure(InputCommand::SetMainAwake(false), now);
            engine.configure(InputCommand::SetMainAwake(true), now);
        } else {
            focus(&mut engine, UI, Preset::desktop());
        }
        take(&mut engine);
        engine.settle_quick(2, Duration::from_secs(2), at(now, 2000));
        quick(&mut engine, false, 2_000_000, at(now, 2000), at(now, 2000));
        assert!(take(&mut engine).0.is_empty());
    }
}

#[test]
fn long_hold_does_not_suspend_private_routes_or_retire_other_buttons() {
    let now = Instant::now();
    let preset = Preset::mapped_xbox();
    let mut engine = handheld(now, GAME, preset);
    engine.keys = SystemKeys::PocketDs;
    engine.set_mapped_sources(Some([1, 2]));
    engine.private_route.request = Some(7);
    engine.set_mapped_active(true);
    button(&mut engine, 1, Button::South, true, now);
    take(&mut engine);
    quick(&mut engine, true, 0, now, now);
    assert!(engine.wants_private_gamepad());
    engine.settle_quick(2, Duration::from_secs(1), at(now, 1000));
    assert!(engine.wants_private_gamepad());
    quick(&mut engine, false, 1_000_000, at(now, 1000), at(now, 1000));
    let (events, out) = take(&mut engine);
    assert!(matches!(events.as_slice(), [InputEvent::Screenshot(_)]));
    assert!(out.is_empty());
    button(&mut engine, 2, Button::Home, true, now);
    assert!(!engine.wants_private_gamepad());
}

#[test]
fn stick_screenshot_uses_the_crossing_and_never_repeats() {
    for mut preset in [Preset::desktop(), Preset::mapped_xbox()] {
        preset.left_stick = StickConfig::for_mode(StickMode::Directions);
        preset.stick_directions[0][0] = Binding::System {
            action: SystemAction::Screenshot,
        };
        let now = Instant::now();
        let mut engine = handheld(now, GAME, preset);
        engine.set_mapped_sources(Some([1, 2]));
        engine.private_route.request = Some(4);
        engine.set_mapped_active(true);
        for ms in [0, 100, 500, 1000] {
            engine.physical(
                PhysicalEvent::Timed {
                    device: 1,
                    at: at(now, ms),
                    sample: DeviceSample::Axis {
                        axis: Axis::LeftY,
                        raw: -32768,
                        normalized: -1.0,
                    },
                },
                at(now, ms),
            );
            engine.tick_game_output(at(now, ms));
        }
        assert!(
            matches!(&take(&mut engine).0[..],[InputEvent::Screenshot(press)] if press.pressed_at == now && press.due_at() == now
            && press.control == SystemControl::Stick {side:StickSide::Left,direction:Navigation::Up})
        );
    }
}

#[test]
fn recovery_batch_never_rearms_a_paired_sidebar_edge() {
    let now = Instant::now();
    for pressed in [true, false] {
        let mut engine = handheld(now, UI, Preset::desktop());
        engine.keys = SystemKeys::Odin3;
        if !pressed {
            quick(&mut engine, true, 1, now, now);
        }
        let mut batch = vec![
            Ok(PhysicalEvent::Resynchronized {
                device: 1,
                held: vec![],
                axes: [0.; 6],
            }),
            Ok(PhysicalEvent::QuickEdge {
                device: 2,
                at: at(now, 1),
                stamp: Duration::from_micros(1001),
                pressed,
            }),
        ];
        engine.recover_managed_pair(1, &mut batch, None);
        for event in batch {
            engine.physical(event.unwrap(), at(now, 1));
        }
        if pressed {
            quick(&mut engine, false, 2001, at(now, 2), at(now, 2));
        }
        assert!(take(&mut engine).0.is_empty());
        quick(&mut engine, true, 3001, at(now, 3), at(now, 3));
        quick(&mut engine, false, 4001, at(now, 4), at(now, 4));
        assert_eq!(take(&mut engine).0.len(), 1);
    }
}
