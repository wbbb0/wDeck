use crate::{InputCommand as Cmd, *};
use evdev::{
    raw_stream::RawDevice, uinput::VirtualDevice, AbsInfo, AbsoluteAxisCode, AttributeSet, BusType,
    InputEvent as E, InputId, KeyCode, UinputAbsSetup,
};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::xproto::{
        AtomEnum, ConnectionExt, CreateWindowAux, InputFocus, PropMode, WindowClass,
    },
    wrapper::ConnectionExt as _,
    CURRENT_TIME,
};
fn source(s: &DeviceSelector, keys: &[u16], kind: &str, manifest: &mut String) -> VirtualDevice {
    let mut k = AttributeSet::new();
    for c in keys {
        k.insert(KeyCode(*c));
    }
    let mut b = VirtualDevice::builder()
        .unwrap()
        .name(&s.name)
        .input_id(InputId::new(
            BusType::BUS_USB,
            s.vendor.unwrap(),
            s.product.unwrap(),
            1,
        ))
        .with_keys(&k)
        .unwrap();
    if kind == "xb360" {
        for a in [0, 1, 2, 3, 4, 5, 16, 17] {
            let (lo, hi) = match a {
                2 | 5 => (0, 255),
                16 | 17 => (-1, 1),
                _ => (-32768, 32767),
            };
            b = b
                .with_absolute_axis(&UinputAbsSetup::new(
                    AbsoluteAxisCode(a),
                    AbsInfo::new(0, lo, hi, 0, 0, 0),
                ))
                .unwrap();
        }
    }
    let mut d = b.build().unwrap();
    let sys = d.get_syspath().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let e = loop {
        if let Some(entry) = fs::read_dir(&sys).unwrap().flatten().find(|e| {
            e.file_name().to_string_lossy().starts_with("event")
                && std::path::Path::new("/dev/input")
                    .join(e.file_name())
                    .exists()
        }) {
            break entry;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    };
    let name = e.file_name().into_string().unwrap();
    let meta = fs::metadata(format!("/dev/input/{name}")).unwrap();
    manifest.push_str(&format!(
        "{kind} {name} {} {} {} {}\n",
        e.path().display(),
        meta.dev(),
        meta.ino(),
        meta.rdev()
    ));
    d
}
fn expect(w: &InputWorker, f: impl Fn(&InputEvent) -> bool) -> InputEvent {
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        let ev = w
            .events
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .unwrap();
        if f(&ev) {
            return ev;
        }
        match ev {
            InputEvent::OutputLost { .. } | InputEvent::Error { .. } => panic!("{ev:?}"),
            _ => (),
        }
    }
}

// Read the event stream, since a momentary release and re-press can be
// invisible in the final EVIOCGKEY/EVIOCGABS snapshot.
fn expect_change(monitor: &mut RawDevice, kind: u16, code: u16, value: i32) {
    expect_reports(monitor, &[&[(kind, code, value)]]);
}

type Change = (u16, u16, i32);

fn expect_reports(monitor: &mut RawDevice, reports: &[&[Change]]) {
    use std::os::fd::AsRawFd;
    let expected: Vec<_> = reports
        .iter()
        .flat_map(|r| r.iter().copied().chain([(0, 0, 0)]))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = vec![];
    while events.len() < expected.len() {
        let mut fds = [crate::wake::readable(monitor.as_raw_fd())];
        crate::wake::wait(
            &mut fds,
            Some(deadline.saturating_duration_since(Instant::now())),
        )
        .unwrap();
        if fds[0].revents == 0 {
            break;
        }
        events.extend(
            monitor
                .fetch_events()
                .unwrap()
                .map(|event| (event.event_type().0, event.code(), event.value())),
        );
        if !expected.starts_with(&events) {
            break;
        }
    }
    assert_eq!(events, expected);
}

fn expect_quiet(monitor: &RawDevice) {
    use std::os::fd::AsRawFd;
    let mut fds = [crate::wake::readable(monitor.as_raw_fd())];
    crate::wake::wait(&mut fds, Some(Duration::ZERO)).unwrap();
    assert_eq!(fds[0].revents, 0, "unexpected Xbox report");
}

fn check_reports(xb: &mut VirtualDevice, monitor: &mut RawDevice) {
    let key = |value| E::new(1, 304, value);
    let axis = |code, value| E::new(3, code, value);
    // A press in one report and a release in the next cannot disappear
    // even when a third report contains both edges before the next poll.
    xb.emit(&[key(1)]).unwrap();
    xb.emit(&[key(0)]).unwrap();
    xb.emit(&[key(1), key(0)]).unwrap();
    xb.emit(&[axis(0, 1)]).unwrap();
    expect_reports(
        monitor,
        &[
            &[(1, 304, 1)],
            &[(1, 304, 0)],
            &[(1, 304, 1)],
            &[(1, 304, 0)],
            &[(3, 0, 1)],
        ],
    );
    xb.emit(&[axis(0, -1), axis(0, 2), axis(2, 1), axis(5, 254)])
        .unwrap();
    xb.emit(&[axis(16, -1), axis(17, -1)]).unwrap();
    xb.emit(&[axis(16, 1)]).unwrap();
    xb.emit(&[axis(16, 0), axis(17, 0)]).unwrap();
    xb.emit(&[axis(0, 0), axis(2, 0), axis(5, 0)]).unwrap();
    expect_reports(
        monitor,
        &[
            &[(3, 0, 2), (3, 2, 1), (3, 5, 254)],
            &[(3, 16, -1), (3, 17, -1)],
            &[(3, 16, 1)],
            &[(3, 16, 0), (3, 17, 0)],
            &[(3, 0, 0), (3, 2, 0), (3, 5, 0)],
        ],
    );
}

fn check_directions(
    w: &InputWorker,
    xb: &mut VirtualDevice,
    kb: &mut VirtualDevice,
    pad: &Gamepad,
    x: &impl Connection,
) {
    let mut monitor = RawDevice::open(pad.node()).unwrap();
    w.send(Cmd::SetDirections {
        generation: 1,
        version: 1,
        table: Some(Box::new(DirectionTable {
            entries: vec![
                DirectionEntry {
                    sequence: vec![Button::Up, Button::Right, Button::Down],
                    keyboard: false,
                },
                DirectionEntry {
                    sequence: vec![Button::Up, Button::Left, Button::Up],
                    keyboard: true,
                },
            ],
        })),
    })
    .unwrap();
    kb.emit(&[E::new(1, 186, 1)]).unwrap();
    expect(w, |e| {
        matches!(
            e,
            InputEvent::DirectionProgress {
                visible: true,
                entered: 0,
                ..
            }
        )
    });
    // One diagonal report must not become two sequence steps. Ordinary held
    // controls and raw analog precision remain continuous throughout the chord.
    xb.emit(&[
        E::new(1, 304, 1),
        E::new(3, 0, 12300),
        E::new(3, 5, 171),
        E::new(3, 16, 1),
        E::new(3, 17, -1),
    ])
    .unwrap();
    expect_reports(&mut monitor, &[&[(1, 304, 1), (3, 0, 12300), (3, 5, 171)]]);
    xb.emit(&[E::new(3, 16, 0), E::new(3, 17, 0)]).unwrap();
    for events in [
        vec![E::new(3, 17, -1)],
        vec![E::new(3, 17, 0)],
        vec![E::new(3, 16, 1)],
        vec![E::new(3, 16, 0)],
        vec![E::new(3, 17, 1)],
    ] {
        xb.emit(&events).unwrap();
    }
    let terminal = expect(w, |e| {
        matches!(
            e,
            InputEvent::DirectionComplete {
                entry: 0,
                keyboard: false,
                ..
            }
        )
    });
    let InputEvent::DirectionComplete { token, .. } = terminal else {
        unreachable!()
    };
    assert!(token.current());
    expect(w, |e| {
        matches!(e, InputEvent::DirectionProgress { visible: false, .. })
    });
    // Release the entry with the final HAT still down. Neither its level nor
    // a later SYN_DROPPED recovery may turn the consumed direction into input.
    kb.emit(&[E::new(1, 186, 0)]).unwrap();
    xb.emit(&[E::new(3, 0, 12301)]).unwrap();
    expect_change(&mut monitor, 3, 0, 12301);
    assert!(monitor.get_key_state().unwrap().contains(KeyCode(304)));
    assert_eq!(monitor.get_abs_state().unwrap()[5].value, 171);
    xb.emit(&[E::new(3, 17, 0), E::new(3, 0, 12302)]).unwrap();
    expect_change(&mut monitor, 3, 0, 12302);
    xb.emit(&[E::new(3, 17, 1)]).unwrap();
    expect_change(&mut monitor, 3, 17, 1);
    xb.emit(&[E::new(3, 17, 0)]).unwrap();
    expect_change(&mut monitor, 3, 17, 0);
    // The keyboard terminal must neutralize earlier game controls before the
    // Shell exists. It carries one private request and no generic action.
    kb.emit(&[E::new(1, 186, 1)]).unwrap();
    expect(w, |e| {
        matches!(
            e,
            InputEvent::DirectionProgress {
                visible: true,
                entered: 0,
                ..
            }
        )
    });
    for events in [
        vec![E::new(3, 17, -1)],
        vec![E::new(3, 17, 0)],
        vec![E::new(3, 16, -1)],
        vec![E::new(3, 16, 0)],
        vec![E::new(3, 17, -1)],
    ] {
        xb.emit(&events).unwrap();
    }
    let InputEvent::DirectionComplete {
        token,
        keyboard: true,
        ..
    } = expect(w, |e| {
        assert!(
            !matches!(e, InputEvent::GamepadState { state, .. } if !state.forwarding()),
            "retirement receipt preceded keyboard terminal: {e:?}"
        );
        matches!(e, InputEvent::DirectionComplete { keyboard: true, .. })
    })
    else {
        unreachable!()
    };
    assert!(token.current());
    assert_eq!(token.request, Some(1));
    expect_reports(&mut monitor, &[&[(1, 304, 0), (3, 0, 0), (3, 5, 0)]]);
    w.send(Cmd::CancelDirectionKeyboard { token }).unwrap();
    kb.emit(&[E::new(1, 186, 0)]).unwrap();
    xb.emit(&[
        E::new(1, 304, 0),
        E::new(3, 17, 0),
        E::new(3, 0, 0),
        E::new(3, 5, 0),
    ])
    .unwrap();
    expect(w, |e| {
        matches!(
            e,
            InputEvent::GamepadState {
                state: PadState::Forwarding,
                ..
            }
        )
    });
    assert!(!w.events.try_iter().any(|e| matches!(
        e,
        InputEvent::System { .. }
            | InputEvent::MappedSystem { .. }
            | InputEvent::DirectionComplete { .. }
    )));
    xb.emit(&[E::new(3, 17, -1)]).unwrap();
    expect_change(&mut monitor, 3, 17, -1);
    xb.emit(&[E::new(3, 17, 0)]).unwrap();
    expect_change(&mut monitor, 3, 17, 0);
    expect_quiet(&monitor);
    // Lost Xbox history cannot renew a prefix or a consumed final direction.
    for completed in [false, true] {
        kb.emit(&[E::new(1, 186, 1)]).unwrap();
        expect(w, |e| {
            matches!(
                e,
                InputEvent::DirectionProgress {
                    visible: true,
                    entered: 0,
                    ..
                }
            )
        });
        xb.emit(&[E::new(3, 17, -1)]).unwrap();
        if completed {
            xb.emit(&[E::new(3, 17, 0)]).unwrap();
            xb.emit(&[E::new(3, 16, 1)]).unwrap();
            xb.emit(&[E::new(3, 16, 0)]).unwrap();
            xb.emit(&[E::new(3, 17, 1)]).unwrap();
            expect(w, |e| {
                matches!(
                    e,
                    InputEvent::DirectionComplete {
                        keyboard: false,
                        ..
                    }
                )
            });
            kb.emit(&[E::new(1, 186, 0)]).unwrap();
        } else {
            expect(w, |e| {
                matches!(
                    e,
                    InputEvent::DirectionProgress {
                        visible: true,
                        entered: 1,
                        ..
                    }
                )
            });
        }
        x.grab_server().unwrap().check().unwrap();
        thread::sleep(Duration::from_millis(100));
        for value in 1..=1024 {
            xb.emit(&[E::new(3, 0, value)]).unwrap();
        }
        xb.emit(&[E::new(3, 0, 13000)]).unwrap();
        x.ungrab_server().unwrap().check().unwrap();
        expect(w, |e| {
            assert!(
                !matches!(
                    e,
                    InputEvent::DirectionComplete { .. }
                        | InputEvent::System { .. }
                        | InputEvent::MappedSystem { .. }
                ),
                "lost report manufactured an action: {e:?}"
            );
            matches!(
                e,
                InputEvent::GamepadState {
                    state: PadState::WaitingRelease,
                    ..
                }
            )
        });
        assert_eq!(monitor.get_abs_state().unwrap()[6].value, 0);
        assert_eq!(monitor.get_abs_state().unwrap()[7].value, 0);
        kb.emit(&[E::new(1, 186, 0)]).unwrap();
        xb.emit(&[E::new(3, 0, 0), E::new(3, 16, 0), E::new(3, 17, 0)])
            .unwrap();
        expect(w, |e| {
            matches!(
                e,
                InputEvent::GamepadState {
                    state: PadState::Forwarding,
                    ..
                }
            )
        });
        expect_quiet(&monitor);
    }
}

fn check_recording(
    w: &InputWorker,
    xb: &mut VirtualDevice,
    kb: &mut VirtualDevice,
    pad: &Gamepad,
    device: u64,
    x: &impl Connection,
) {
    let monitor = RawDevice::open(pad.node()).unwrap();
    let mut table = InputRoutes::new(1);
    table
        .set(
            InputOwner {
                layer: InputLayer::Foreground,
                instance: 1,
            },
            &[InputRule::receive(InputMask::ALL)],
        )
        .unwrap();
    let barrier = |revision| {
        let mut table = table.clone();
        table.revision = revision;
        w.send(Cmd::SetRoutes {
            generation: 11,
            routes: Box::new(table),
        })
        .unwrap();
        expect(w, |e| {
            *e == InputEvent::RoutesReady {
                generation: 11,
                revision,
            }
        });
    };
    barrier(1);
    let observation = Observation {
        device,
        generation: 1,
    };
    w.send(Cmd::StartDirectionRecording {
        generation: 11,
        observation,
    })
    .unwrap();
    barrier(2);
    let sample = |button| {
        expect(w, |e| {
            assert!(
                !matches!(
                    e,
                    InputEvent::Navigate { .. }
                        | InputEvent::Routed { .. }
                        | InputEvent::System { .. }
                        | InputEvent::MappedSystem { .. }
                ),
                "recording leaked navigation or action: {e:?}"
            );
            let expected = InputEvent::Observed {
                observation,
                sample: DeviceSample::Button {
                    button,
                    pressed: true,
                },
            };
            if matches!(e, InputEvent::Observed { .. }) {
                assert_eq!(*e, expected);
            }
            *e == expected
        })
    };
    // Same-report diagonal is not two steps. Its center release lets the next
    // full report start the sequence. Real axes and the paired Fn stay silent.
    xb.emit(&[
        E::new(3, 16, 1),
        E::new(3, 17, -1),
        E::new(3, 16, 0),
        E::new(3, 17, 0),
    ])
    .unwrap();
    xb.emit(&[E::new(3, 16, -1)]).unwrap();
    sample(Button::Left);
    xb.emit(&[E::new(3, 16, 0)]).unwrap();
    xb.emit(&[E::new(3, 16, 1), E::new(3, 17, -1)]).unwrap();
    xb.emit(&[E::new(3, 16, 0), E::new(3, 17, 0)]).unwrap();
    kb.emit(&[E::new(1, 185, 1), E::new(1, 185, 0)]).unwrap();
    xb.emit(&[E::new(3, 0, 6000)]).unwrap();
    xb.emit(&[E::new(3, 0, 0)]).unwrap();
    xb.emit(&[E::new(3, 17, -1)]).unwrap();
    sample(Button::Up);
    xb.emit(&[E::new(3, 16, 1)]).unwrap();
    sample(Button::Right);
    xb.emit(&[E::new(3, 17, 0), E::new(3, 16, 0)]).unwrap();
    for _ in 0..2 {
        xb.emit(&[E::new(3, 17, -1)]).unwrap();
        xb.emit(&[E::new(3, 17, 0)]).unwrap();
        sample(Button::Up);
    }
    xb.emit(&[E::new(1, 305, 1), E::new(1, 305, 0)]).unwrap();
    sample(Button::East);
    xb.emit(&[E::new(1, 304, 1)]).unwrap();
    sample(Button::South);
    w.send(Cmd::StopObservation(observation)).unwrap();
    barrier(3);
    xb.emit(&[E::new(1, 304, 0)]).unwrap();
    barrier(4);
    assert!(!w.events.try_iter().any(|e| matches!(
        e,
        InputEvent::Navigate { .. } | InputEvent::Routed { .. } | InputEvent::Observed { .. }
    )));
    xb.emit(&[E::new(1, 304, 1)]).unwrap();
    expect(w, |e| {
        assert!(
            !matches!(
                e,
                InputEvent::Routed {
                    phase: InputPhase::Release,
                    ..
                }
            ),
            "held recording button leaked a release: {e:?}"
        );
        matches!(
            e,
            InputEvent::Routed {
                action: RoutedAction::Navigation(Navigation::Confirm),
                phase: InputPhase::Press,
                ..
            }
        )
    });
    xb.emit(&[E::new(1, 304, 0)]).unwrap();
    expect(w, |e| {
        matches!(
            e,
            InputEvent::Routed {
                action: RoutedAction::Navigation(Navigation::Confirm),
                phase: InputPhase::Release,
                ..
            }
        )
    });
    expect_quiet(&monitor);

    let second = Observation {
        generation: 2,
        ..observation
    };
    w.send(Cmd::StartDirectionRecording {
        generation: 11,
        observation: second,
    })
    .unwrap();
    barrier(5);
    x.grab_server().unwrap().check().unwrap();
    // Axis samples are intentionally filtered during recording. Force the
    // worker into a real focus query rather than racing a fast idle consumer.
    let mut blocked = table.clone();
    blocked.revision = 6;
    w.send(Cmd::SetRoutes {
        generation: 11,
        routes: Box::new(blocked),
    })
    .unwrap();
    thread::sleep(Duration::from_millis(100));
    for value in 1..=1024 {
        xb.emit(&[E::new(3, 0, value)]).unwrap();
    }
    xb.emit(&[E::new(3, 17, -1)]).unwrap();
    x.ungrab_server().unwrap().check().unwrap();
    expect(w, |e| {
        assert!(
            !matches!(
                e,
                InputEvent::Observed { .. }
                    | InputEvent::Navigate { .. }
                    | InputEvent::Routed { .. }
            ),
            "lost report manufactured recording input: {e:?}"
        );
        *e == InputEvent::ObservationLost(second)
    });
    let third = Observation {
        generation: 3,
        ..observation
    };
    w.send(Cmd::StartDirectionRecording {
        generation: 11,
        observation: third,
    })
    .unwrap();
    barrier(7);
    xb.emit(&[E::new(3, 0, 0), E::new(3, 17, 0)]).unwrap();
    barrier(8);
    xb.emit(&[E::new(3, 17, 1)]).unwrap();
    expect(w, |e| {
        *e == InputEvent::Observed {
            observation: third,
            sample: DeviceSample::Button {
                button: Button::Down,
                pressed: true,
            },
        }
    });
    w.send(Cmd::StopObservation(third)).unwrap();
    barrier(9);
    xb.emit(&[E::new(3, 17, 0)]).unwrap();
    expect_quiet(&monitor);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_handoffs() {
    xbox_handoffs(false, false, false, false);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_mapped_handoffs() {
    xbox_handoffs(true, false, false, false);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_seat_reissue() {
    xbox_handoffs(true, true, false, false);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_direction_instructions() {
    xbox_handoffs(false, false, true, false);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_direction_recording() {
    xbox_handoffs(false, false, false, true);
}

fn xbox_handoffs(custom: bool, seat: bool, directions: bool, recording: bool) {
    if std::env::var("WDECK_TEST_UINPUT").as_deref() != Ok("1") {
        return;
    }
    // Keep the managed manifest and DISPLAY private while other tests run.
    if std::env::var_os("WDECK_TEST_ROUTE_CHILD").is_none() {
        let runtime = tempfile::tempdir().unwrap();
        let (_x, display) = super::x11::start();
        let mut controller = seat.then(|| std::process::Command::new("python3")
            .args(["-I", "-B", "-c", "import time,sys,os\nfor _ in range(4500):\n if os.path.exists(sys.argv[1]): break\n time.sleep(.01)"])
            .arg(runtime.path().join("stop")).spawn().unwrap());
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        if let Some(watcher) = controller.as_ref() {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", watcher.id())).unwrap();
            let start = stat
                .rsplit_once(')')
                .unwrap()
                .1
                .split_ascii_whitespace()
                .nth(19)
                .unwrap();
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) },
                0
            );
            let since = time.tv_sec * 1_000_000_000 + time.tv_nsec;
            let run = runtime.path().join("wdeck");
            std::fs::create_dir_all(&run).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
            let marker = run.join("controller-seat");
            std::fs::write(
                &marker,
                format!("seat1 {} {start} 1 active {since} 0\n", watcher.id()),
            )
            .unwrap();
            std::fs::set_permissions(marker, std::fs::Permissions::from_mode(0o600)).unwrap();
            child
                .env("WDECK_PLATFORM", "gamescope-x86_64")
                .env("WDECK_CONTROLLER_PID", watcher.id().to_string());
        }
        let status = child
            .args([
                "--ignored",
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env("WDECK_TEST_ROUTE_CHILD", "1")
            .env("WDECK_MANAGED", "1")
            .env("DISPLAY", display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .status()
            .unwrap();
        if let Some(ref mut watcher) = controller {
            let _ = watcher.kill();
            watcher.wait().unwrap();
        }
        assert!(status.success());
        return;
    }
    let s: Vec<DeviceSelector> =
        serde_json::from_str(include_str!("../../../../platform/armada/devices.json")).unwrap();
    let mut m = String::new();
    let make_xbox = |manifest: &mut String| {
        source(
            &s[0],
            &[304, 305, 307, 308, 310, 311, 314, 315, 317, 318],
            "xb360",
            manifest,
        )
    };
    let mut xb = make_xbox(&mut m);
    let mut kb = source(
        &s[1],
        &[183, 184, 185, 186, 187, 188, 189],
        "keyboard",
        &mut m,
    );
    let path = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("wdeck");
    fs::create_dir_all(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(path.join("controller-targets"), &m).unwrap();
    fs::set_permissions(
        path.join("controller-targets"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (x, i) = x11rb::connect(None).unwrap();
    let root = x.setup().roots[i].root;
    let atom = x
        .intern_atom(false, b"GAMESCOPE_FOCUSED_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let windows = [0, 400].map(|offset| {
        let win = x.generate_id().unwrap();
        x.create_window(
            0,
            win,
            root,
            offset,
            0,
            400,
            300,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        x.map_window(win).unwrap().check().unwrap();
        win
    });
    let p = [Gamepad::create().unwrap(), Gamepad::create().unwrap()];
    let read = p.each_ref().map(|p| RawDevice::open(p.node()).unwrap());
    let blocker = seat.then(|| {
        let node = m.split_whitespace().nth(1).unwrap();
        let mut raw = RawDevice::open(format!("/dev/input/{node}")).unwrap();
        raw.grab().unwrap();
        raw
    });
    let w = spawn(InputOptions {
        system_keys: if directions {
            SystemKeys::Odin3
        } else {
            SystemKeys::Generic
        },
        display: Some(std::env::var("DISPLAY").unwrap()),
        devices: s[..2].to_vec(),
    })
    .unwrap();
    let seat_sequence = std::cell::Cell::new(None);
    let expect_seat = |state| {
        let InputEvent::SeatActivity(activity) = expect(
            &w,
            |event| matches!(event, InputEvent::SeatActivity(activity) if activity.state == state),
        ) else {
            unreachable!()
        };
        seat_sequence.set(activity.ticket().map(|_| activity.sequence));
    };
    if seat {
        expect_seat(SeatActivityState::Active);
    }
    if let Some(blocker) = blocker {
        expect(&w, |e| {
            matches!(
                e,
                InputEvent::Error {
                    kind: InputErrorKind::Device,
                    ..
                }
            )
        });
        kb.emit(&[E::new(1, 184, 1), E::new(1, 184, 0)]).unwrap();
        thread::sleep(Duration::from_millis(90));
        assert!(!w.events.try_iter().any(|e| matches!(
            e,
            InputEvent::DeviceAdded(_) | InputEvent::QuickAccess { .. }
        )));
        drop(blocker);
    }
    let expect_pair = || {
        let mut pair = [None, None];
        for _ in 0..2 {
            let InputEvent::DeviceAdded(info) =
                expect(&w, |ev| matches!(ev, InputEvent::DeviceAdded(_)))
            else {
                unreachable!()
            };
            let index = s[..2]
                .iter()
                .position(|selector| selector.path.as_ref() == Some(&info.path))
                .unwrap();
            assert!(pair[index].replace(info.id).is_none(), "duplicate source");
        }
        pair.map(Option::unwrap)
    };
    let [original_xbox, original_keyboard] = expect_pair();
    let key = |pressed| E::new(1, 304, pressed);
    let keyboard = |pressed| E::new(1, 307, pressed);
    let mouse = |pressed| E::new(1, 305, pressed);
    let keys_down = || {
        x.query_keymap()
            .unwrap()
            .reply()
            .unwrap()
            .keys
            .into_iter()
            .any(|byte| byte != 0)
    };
    let send = |cmd| w.send(cmd).unwrap();
    let active = |wanted: bool| {
        expect(
            &w,
            |e| matches!(e, InputEvent::GamepadState { state, .. } if state.forwarding() == wanted),
        )
    };
    let held = |i: usize| read[i].get_key_state().unwrap().contains(KeyCode(304));
    let focus = |g: u64, i: usize| {
        let window = windows[i];
        send(Cmd::BeginFocus {
            generation: g,
            seat_sequence: seat_sequence.get(),
        });
        expect(&w, |e| *e == InputEvent::Stopped { generation: g });
        assert!(!held(1 - i));
        assert!(!keys_down(), "departing window left injected keys held");
        assert_eq!(read[1 - i].get_abs_state().unwrap()[2].value, 0);
        x.change_property32(PropMode::REPLACE, root, atom, AtomEnum::CARDINAL, &[window])
            .unwrap()
            .check()
            .unwrap();
        x.set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let mut preset = Preset::mapped_xbox();
        if custom && !seat && g == 11 {
            for (source, button) in [(Button::East, Button::West), (Button::West, Button::East)] {
                preset
                    .bindings
                    .insert(source, Binding::GamepadButton { button });
            }
        } else if custom {
            preset.bindings.insert(
                Button::West,
                Binding::Chord {
                    keys: vec![Key::Control, Key::S],
                },
            );
            preset.bindings.insert(
                Button::East,
                Binding::MouseButton {
                    button: MouseButton::Right,
                },
            );
            preset.fn_bindings.insert(Button::South, Binding::Disabled);
            if g == 12 {
                preset.fn_button = Some(Button::LeftTrigger);
            }
            if g == 13 {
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
            }
        }
        send(Cmd::ConfirmFocus {
            seat_sequence: seat_sequence.get(),
            generation: g,
            target: Target::Game { window },
            preset: super::mapped_shortcuts(preset, g),
            keyboard_capture: None,
        });
        expect(&w, |e| *e == InputEvent::FocusReady { generation: g });
        send(Cmd::RouteGamepad {
            generation: g,
            request: g,
            pad: Some(p[i].clone()),
        });
    };
    // Block the input worker inside its periodic focus check and overflow
    // the real evdev queue without changing the focused game.
    let overflow =
        |xb: &mut VirtualDevice, button, stick, hat, during: &mut dyn FnMut(&mut VirtualDevice)| {
            x.grab_server().unwrap().check().unwrap();
            thread::sleep(Duration::from_millis(100));
            xb.emit(&[key(button), E::new(3, 16, hat)]).unwrap();
            for n in 0..1024 {
                xb.emit(&[E::new(3, 0, n + 1)]).unwrap();
            }
            xb.emit(&[E::new(3, 0, stick)]).unwrap();
            during(xb);
            x.ungrab_server().unwrap().check().unwrap();
        };
    let mut elapsed = vec![];
    // Resting Xbox axes need not be exactly zero across a focus handoff.
    xb.emit(&[E::new(3, 0, 639), E::new(3, 1, 95)]).unwrap();
    for g in 1..=10u64 {
        let i = (g as usize - 1) % 2;
        focus(g, i);
        if g > 1 {
            active(false);
            let mut released = vec![key(0)];
            if custom {
                released.extend([keyboard(0), E::new(3, 2, 0)]);
            }
            xb.emit(&released).unwrap();
        }
        active(true);
        // A residual axis must not be replayed into the newly focused game.
        assert_eq!(read[i].get_abs_state().unwrap()[0].value, 0);
        if g == 1 {
            check_reports(&mut xb, &mut RawDevice::open(p[i].node()).unwrap());
        }
        if directions {
            check_directions(&w, &mut xb, &mut kb, &p[i], &x);
            send(Cmd::Shutdown);
            w.thread.join().unwrap();
            return;
        }
        if recording {
            send(Cmd::BeginFocus {
                generation: 11,
                seat_sequence: seat_sequence.get(),
            });
            expect(&w, |e| *e == InputEvent::Stopped { generation: 11 });
            send(Cmd::ConfirmFocus {
                generation: 11,
                seat_sequence: seat_sequence.get(),
                target: Target::Ui { window: windows[i] },
                preset: Preset::desktop(),
                keyboard_capture: None,
            });
            expect(&w, |e| *e == InputEvent::FocusReady { generation: 11 });
            check_recording(&w, &mut xb, &mut kb, &p[i], original_xbox, &x);
            send(Cmd::Shutdown);
            w.thread.join().unwrap();
            return;
        }
        if !custom && g == 1 {
            let mut monitor = RawDevice::open(p[i].node()).unwrap();
            // Center residual Y so an unrelated change cannot mask a pulse.
            xb.emit(&[E::new(3, 1, 3300)]).unwrap();
            xb.emit(&[E::new(3, 1, 0)]).unwrap();
            expect_reports(&mut monitor, &[&[(3, 1, 3300)], &[(3, 1, 0)]]);
            xb.emit(&[
                key(1),
                E::new(3, 0, 23111),
                E::new(3, 5, 171),
                E::new(3, 16, -1),
            ])
            .unwrap();
            expect_reports(
                &mut monitor,
                &[&[(1, 304, 1), (3, 0, 23111), (3, 5, 171), (3, 16, -1)]],
            );
            // Keep acceleration, steering and A held through the overrun.
            // The new vertical HAT value fences the recovered snapshot.
            overflow(&mut xb, 1, 23111, -1, &mut |pad| {
                pad.emit(&[E::new(3, 17, 1)]).unwrap();
            });
            expect_change(&mut monitor, 3, 17, 1);
            assert_eq!(read[i].get_abs_state().unwrap()[5].value, 171);
            overflow(&mut xb, 1, 23500, 1, &mut |pad| {
                pad.emit(&[E::new(3, 5, 172)]).unwrap();
            });
            expect_reports(&mut monitor, &[&[(3, 0, 23500), (3, 5, 172), (3, 16, 1)]]);
            overflow(&mut xb, 0, 0, 0, &mut |pad| {
                pad.emit(&[E::new(3, 5, 0), E::new(3, 17, 0)]).unwrap();
            });
            expect_reports(
                &mut monitor,
                &[&[(1, 304, 0), (3, 0, 0), (3, 5, 0), (3, 16, 0), (3, 17, 0)]],
            );
            assert!(!held(i) && !held(1 - i));
            for event in w.events.try_iter() {
                assert!(
                    !matches!(
                        event,
                        InputEvent::DeviceRemoved { .. }
                            | InputEvent::DeviceAdded(_)
                            | InputEvent::OutputLost { .. }
                            | InputEvent::GamepadState { .. }
                            | InputEvent::MappedSystem { .. }
                            | InputEvent::System { .. }
                    ),
                    "Xbox overrun interrupted the route: {event:?}"
                );
            }
        }
        if g <= 2 {
            let mut monitor = RawDevice::open(p[i].node()).unwrap();
            let mut change = |xb: &mut VirtualDevice, event: E| {
                xb.emit(&[event]).unwrap();
                expect_change(
                    &mut monitor,
                    event.event_type().0,
                    event.code(),
                    event.value(),
                );
            };
            let mut function = |down: bool| {
                kb.emit(&[E::new(1, 185, i32::from(down))]).unwrap();
                let expected = if down {
                    PadState::MappedFunctionLayer
                } else {
                    PadState::Forwarding
                };
                expect(
                    &w,
                    |e| matches!(e, InputEvent::GamepadState { state, .. } if *state == expected),
                );
            };
            change(&mut xb, key(1));
            change(&mut xb, E::new(3, 0, 18200));
            change(&mut xb, E::new(3, 2, 195));
            function(true);
            change(&mut xb, E::new(3, 0, 19700));
            assert!(held(i));
            assert_eq!(read[i].get_abs_state().unwrap()[2].value, 195);
            if g == 1 {
                function(false);
            }
            change(&mut xb, key(0));
            change(&mut xb, E::new(3, 2, 0));
            if g == 2 {
                function(false);
            }
            change(&mut xb, E::new(3, 0, 0));
            // In this custom layout only new Fn+A presses are disabled.
            function(true);
            if custom {
                // Keep all 48 presses, but fence each group with a real axis
                // report. A full 144-event burst can overflow evdev before
                // the consumer runs, testing SYN_DROPPED instead of Fn+A.
                for marker in [1500, 1600, 1700, 1800, 1900, 2000] {
                    for _ in 0..8 {
                        xb.emit(&[key(1), key(0)]).unwrap();
                    }
                    change(&mut xb, E::new(3, 0, marker));
                }
            } else {
                change(&mut xb, key(1));
                change(&mut xb, key(0));
            }
            function(false);
            change(&mut xb, E::new(3, 0, 1000));
            change(&mut xb, E::new(3, 0, 0));
            // Clear residual Y from the level restoration above. Suspending
            // an off-center report legitimately emits its neutral value.
            change(&mut xb, E::new(3, 1, 3900));
            change(&mut xb, E::new(3, 1, 0));
            // A held Up is never reclaimed by Fn. Its next fresh press
            // belongs to the keyboard and must not emit a transient HAT.
            change(&mut xb, E::new(3, 17, -1));
            function(true);
            change(&mut xb, E::new(3, 0, 5300));
            change(&mut xb, E::new(3, 17, 0));
            // Down requests an application exactly once. Both HAT edges stay
            // private to the shortcut, even with a continuous stick report.
            xb.emit(&[E::new(3, 17, 1)]).unwrap();
            expect(&w, |e| {
                *e == InputEvent::MappedSystem {
                    generation: g,
                    request: g,
                    action: SystemAction::SwitchApplication {
                        version: g,
                        index: 0,
                    },
                }
            });
            xb.emit(&[E::new(3, 17, 0)]).unwrap();
            change(&mut xb, E::new(3, 0, 5400));
            assert!(!w.events.try_iter().any(|event| matches!(
                event,
                InputEvent::System { .. }
                    | InputEvent::MappedSystem { .. }
                    | InputEvent::OutputLost { .. }
                    | InputEvent::Error { .. }
            )));
            xb.emit(&[E::new(3, 17, -1)]).unwrap();
            expect(&w, |e| {
                matches!(
                    e,
                    InputEvent::MappedSystem {
                        action: SystemAction::ToggleKeyboard,
                        ..
                    }
                )
            });
            expect_change(&mut monitor, 3, 0, 0);
            send(Cmd::KeyboardCapture {
                generation: g,
                token: 0,
            });
            kb.emit(&[E::new(1, 185, 0)]).unwrap();
            xb.emit(&[E::new(3, 17, 0), E::new(3, 0, 0)]).unwrap();
            active(true);
            xb.emit(&[key(1)]).unwrap();
            expect_change(&mut monitor, 1, 304, 1);
            xb.emit(&[key(0)]).unwrap();
            expect_change(&mut monitor, 1, 304, 0);
        }
        if g == 1 && !seat {
            // Fn held before loss, a complete tap during loss, and both
            // queues overflowing all require real release without replay.
            let taps: &[usize] = if custom { &[1] } else { &[0, 1, 128] };
            for &taps in taps {
                if taps == 0 {
                    kb.emit(&[E::new(1, 185, 1)]).unwrap();
                }
                let monitor = RawDevice::open(p[i].node()).unwrap();
                overflow(&mut xb, 1, 23111, -1, &mut |_| {
                    for _ in 0..taps {
                        kb.emit(&[E::new(1, 185, 1), E::new(1, 185, 0)]).unwrap();
                    }
                });
                if taps == 0 {
                    kb.emit(&[E::new(1, 185, 0)]).unwrap();
                }
                expect(&w, |event| {
                    assert!(
                        !matches!(
                            event,
                            InputEvent::DeviceRemoved { .. }
                                | InputEvent::DeviceAdded(_)
                                | InputEvent::System { .. }
                                | InputEvent::MappedSystem { .. }
                                | InputEvent::SidebarGesture { .. }
                        ),
                        "{event:?}"
                    );
                    matches!(
                        event,
                        InputEvent::GamepadState {
                            state: PadState::WaitingRelease,
                            ..
                        }
                    )
                });
                assert!(!held(i) && !held(1 - i));
                xb.emit(&[key(0), E::new(3, 0, 0), E::new(3, 16, 0)])
                    .unwrap();
                active(true);
                expect_quiet(&monitor);
            }
        }
        if custom && g == 1 {
            use x11rb::protocol::xproto::KeyButMask;
            x.warp_pointer(0u32, windows[i], 0, 0, 0, 0, 40, 40)
                .unwrap()
                .check()
                .unwrap();
            xb.emit(&[mouse(1)]).unwrap();
            let end = Instant::now() + Duration::from_secs(1);
            while !x
                .query_pointer(windows[i])
                .unwrap()
                .reply()
                .unwrap()
                .mask
                .contains(KeyButMask::BUTTON3)
            {
                assert!(Instant::now() < end, "mapped mouse press never arrived");
                thread::sleep(Duration::from_millis(1));
            }
            xb.emit(&[mouse(0)]).unwrap();
        }
        if g == 1 && std::env::var_os("WDECK_XBOX_MEASURE").is_some() {
            super::replay::load::gamepad(&mut xb, &read[i], p[i].node());
        }
        for t in 1..=50 {
            let now = Instant::now();
            xb.emit(&[E::new(3, 0, t * 251)]).unwrap();
            while read[i].get_abs_state().unwrap()[0].value != t * 251 {
                assert!(now.elapsed() < Duration::from_millis(300));
                thread::sleep(Duration::from_micros(50));
            }
            elapsed.push(now.elapsed().as_micros());
            assert_eq!(read[1 - i].get_abs_state().unwrap()[0].value, 0);
            thread::sleep(Duration::from_millis(4));
        }
        let mut pressed = vec![E::new(3, 0, 639), key(1)];
        if custom {
            pressed.extend([keyboard(1), E::new(3, 2, 193)]);
        }
        xb.emit(&pressed).unwrap();
        let limit = Instant::now() + Duration::from_secs(1);
        while !held(i) {
            assert!(Instant::now() < limit);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!held(1 - i));
        if custom {
            assert!(keys_down(), "mapped chord did not arrive");
            assert_eq!(read[i].get_abs_state().unwrap()[2].value, 193);
        }
    }
    if custom {
        send(Cmd::RouteGamepad {
            generation: 10,
            request: 20,
            pad: None,
        });
        expect(&w, |event| {
            matches!(
                event,
                InputEvent::GamepadState {
                    generation: 10,
                    request: 20,
                    state: PadState::Neutral
                }
            )
        });
        assert!(!held(1));
        assert!(!keys_down());
        assert_eq!(read[1].get_abs_state().unwrap()[2].value, 0);
        send(Cmd::RouteGamepad {
            generation: 10,
            request: 21,
            pad: Some(p[1].clone()),
        });
        expect(&w, |event| {
            matches!(
                event,
                InputEvent::GamepadState {
                    generation: 10,
                    request: 21,
                    state: PadState::WaitingRelease
                }
            )
        });
        xb.emit(&[key(0), keyboard(0), E::new(3, 2, 0)]).unwrap();
        active(true);
        xb.emit(&[key(1)]).unwrap();
        let end = Instant::now() + Duration::from_secs(1);
        while !held(1) {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(1));
        }
    }
    if seat {
        let manifest = path.join("controller-targets");
        let ack = path.join("controller-neutral");
        let stage = path.join("next");
        let replace = || {
            fs::write(&stage, &m).unwrap();
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o600)).unwrap();
            fs::rename(&stage, &manifest).unwrap();
        };
        let authority = path.join("controller-seat");
        let initial = fs::read_to_string(&authority).unwrap();
        let fields: Vec<_> = initial.split_ascii_whitespace().collect();
        let publish = |revision, state, loss: Option<i64>| {
            let mut current = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut current) },
                0
            );
            let now = current.tv_sec * 1_000_000_000 + current.tv_nsec;
            let lost = loss.unwrap_or(now);
            fs::write(
                &stage,
                format!(
                    "seat1 {} {} {revision} {state} {now} {lost}\n",
                    fields[1], fields[2]
                ),
            )
            .unwrap();
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o600)).unwrap();
            fs::rename(&stage, &authority).unwrap();
            lost
        };
        let mut lost = None;
        for round in 0..4 {
            let meta = fs::metadata(&manifest).unwrap();
            let expected = format!("neutral {} {}\n", meta.dev(), meta.ino());
            let start = Instant::now();
            match round {
                0 => fs::remove_file(&manifest).unwrap(),
                1 => replace(),
                2 => {
                    lost = Some(publish(2, "inactive", None));
                    fs::remove_file(&manifest).unwrap();
                    expect_seat(SeatActivityState::Inactive);
                }
                _ => {
                    fs::write(path.parent().unwrap().join("stop"), b"").unwrap();
                    expect_seat(SeatActivityState::Unknown);
                }
            }
            for _ in 0..2 {
                expect(&w, |e| matches!(e, InputEvent::DeviceRemoved { .. }));
            }
            expect(&w, |e| {
                matches!(
                    e,
                    InputEvent::OutputLost { reason: OutputLoss::Device(_), .. } if round < 2
                ) || matches!(
                    e,
                    InputEvent::OutputLost { reason: OutputLoss::SeatUnavailable, .. } if round >= 2
                )
            });
            while fs::read_to_string(&ack).ok().as_ref() != Some(&expected) {
                assert!(
                    start.elapsed() < Duration::from_millis(250),
                    "late neutralization"
                );
                thread::sleep(Duration::from_millis(1));
            }
            assert!(!held(1) && !keys_down());
            println!(
                "seat {round} neutral receipt {} us",
                start.elapsed().as_micros()
            );
            if round != 1 {
                for line in m.lines() {
                    let mut raw = RawDevice::open(format!(
                        "/dev/input/{}",
                        line.split_whitespace().nth(1).unwrap()
                    ))
                    .unwrap();
                    raw.grab().unwrap();
                }
                replace();
            }
            if round == 2 {
                publish(3, "active", lost);
                expect_seat(SeatActivityState::Active);
            }
            if round == 3 {
                thread::sleep(Duration::from_millis(900));
                assert!(!w
                    .events
                    .try_iter()
                    .any(|e| matches!(e, InputEvent::DeviceAdded(_))));
                break;
            }
            let [xbox, keyboard] = expect_pair();
            assert_ne!(xbox, original_xbox);
            assert_ne!(keyboard, original_keyboard);
            focus(if round == 2 { 14 } else { 11 + round }, 1);
            active(false);
            assert!(!held(1));
            xb.emit(&[key(0)]).unwrap();
            active(true);
            xb.emit(&[key(1)]).unwrap();
            let end = Instant::now() + Duration::from_secs(1);
            while !held(1) {
                assert!(Instant::now() < end);
                thread::sleep(Duration::from_millis(1));
            }
        }
        send(Cmd::Shutdown);
        w.thread.join().unwrap();
        return;
    }
    // Replace a held physical controller. Both the source removal and the
    // output failure must arrive, and the game must keep its original node.
    drop(xb);
    let (mut removed, mut lost) = (false, false);
    let deadline = Instant::now() + Duration::from_secs(4);
    while !removed || !lost {
        let event = w
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        match event {
            InputEvent::DeviceRemoved { device } => {
                assert_eq!(device, original_xbox);
                assert!(!removed);
                removed = true;
            }
            InputEvent::OutputLost {
                generation: 10,
                reason: OutputLoss::Device(_),
            } => lost = true,
            InputEvent::OutputLost { .. } => panic!("{event:?}"),
            _ => (),
        }
    }
    assert!(!held(1));
    let mut fresh = String::new();
    let mut replacement = make_xbox(&mut fresh);
    fresh.push_str(m.lines().nth(1).unwrap());
    fresh.push('\n');
    let stage = path.join("next");
    fs::write(&stage, fresh).unwrap();
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(stage, path.join("controller-targets")).unwrap();
    let InputEvent::DeviceAdded(new_source) = expect(&w, |ev| {
        assert!(!matches!(ev, InputEvent::DeviceRemoved { .. }), "{ev:?}");
        matches!(ev, InputEvent::DeviceAdded(_))
    }) else {
        unreachable!()
    };
    assert_eq!(new_source.path, "inputplumber:xb360");
    assert_ne!(new_source.id, original_xbox);
    assert_ne!(new_source.id, original_keyboard);
    focus(11, 1);
    active(true);
    if std::env::var_os("WDECK_XBOX_MEASURE").is_some() {
        super::replay::load::resources("after-source-replacement");
    }
    replacement.emit(&[key(1)]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !held(1) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!held(0));
    if custom {
        let mut monitor = RawDevice::open(p[1].node()).unwrap();
        // The replacement source now uses a one-to-one East/West swap.
        // A new held button in the snapshot must release on the same target.
        overflow(&mut replacement, 1, 21000, 0, &mut |pad| {
            pad.emit(&[keyboard(1)]).unwrap();
        });
        expect_reports(&mut monitor, &[&[(1, 305, 1), (3, 0, 21000)]]);
        replacement.emit(&[keyboard(0), E::new(3, 0, 0)]).unwrap();
        expect_reports(&mut monitor, &[&[(1, 305, 0), (3, 0, 0)]]);
        replacement.emit(&[key(0), E::new(3, 2, 200)]).unwrap();
        focus(12, 0);
        active(false);
        let fn_layer = || {
            expect(&w, |event| {
                matches!(
                    event,
                    InputEvent::GamepadState {
                        generation: 12,
                        state: PadState::MappedFunctionLayer,
                        ..
                    }
                )
            })
        };
        replacement.emit(&[E::new(3, 2, 0)]).unwrap();
        active(true);
        // LT is on the overflowing node. Its final low level cannot prove
        // that the new A press belonged to the base layer.
        let monitor = RawDevice::open(p[0].node()).unwrap();
        overflow(&mut replacement, 1, 23111, -1, &mut |pad| {
            pad.emit(&[E::new(3, 2, 200), E::new(3, 2, 0)]).unwrap();
        });
        expect(&w, |event| {
            matches!(
                event,
                InputEvent::GamepadState {
                    generation: 12,
                    state: PadState::WaitingRelease,
                    ..
                }
            )
        });
        replacement
            .emit(&[key(0), E::new(3, 0, 0), E::new(3, 16, 0)])
            .unwrap();
        active(true);
        expect_quiet(&monitor);
        // The release eventually re-arms LT independently of how the held
        // sample was ingested, and the report's last LT edge sets the Fn layer.
        replacement.emit(&[key(1), E::new(3, 2, 200)]).unwrap();
        fn_layer();
        assert!(!held(0));
        send(Cmd::KeyboardCapture {
            generation: 12,
            token: 4,
        });
        active(false);
        send(Cmd::KeyboardCapture {
            generation: 12,
            token: 0,
        });
        expect(&w, |event| {
            matches!(
                event,
                InputEvent::GamepadState {
                    generation: 12,
                    state: PadState::WaitingRelease,
                    ..
                }
            )
        });
        replacement.emit(&[key(0), E::new(3, 2, 0)]).unwrap();
        active(true);
        replacement.emit(&[E::new(3, 2, 200), key(1)]).unwrap();
        fn_layer();
        assert!(!held(0));

        replacement.emit(&[key(0), E::new(3, 2, 0)]).unwrap();
        focus(13, 0);
        active(true);
        use x11rb::protocol::{xproto, xtest::ConnectionExt as _};
        let min = x.setup().min_keycode;
        let map = x
            .get_keyboard_mapping(min, x.setup().max_keycode - min + 1)
            .unwrap()
            .reply()
            .unwrap();
        let ctrl = min
            + map
                .keysyms
                .chunks_exact(usize::from(map.keysyms_per_keycode))
                .position(|level| level[0] == 0xffe3)
                .unwrap() as u8;
        let external_control = |pressed: bool| {
            x.xtest_fake_input(
                xproto::KEY_PRESS_EVENT + u8::from(!pressed),
                ctrl,
                0,
                0,
                0,
                0,
                0,
            )
            .unwrap()
            .check()
            .unwrap();
        };
        let ctrl_down = || {
            let keys = x.query_keymap().unwrap().reply().unwrap().keys;
            keys[usize::from(ctrl / 8)] & (1 << (ctrl % 8)) != 0
        };
        let keyboard_request = |event: &InputEvent| {
            matches!(
                event,
                InputEvent::MappedSystem {
                    generation: 13,
                    action: SystemAction::ToggleKeyboard,
                    ..
                }
            )
        };
        external_control(true);
        assert!(ctrl_down());
        // The first two edges are a complete Xbox tap. Even its press must
        // wait until the later system action has been arbitrated.
        let monitor = RawDevice::open(p[0].node()).unwrap();
        replacement
            .emit(&[
                E::new(1, 308, 1),
                E::new(1, 308, 0),
                keyboard(1),
                key(1),
                mouse(1),
            ])
            .unwrap();
        expect(&w, keyboard_request);
        assert!(
            ctrl_down(),
            "a canceled CTRL press released a key held by another X11 client"
        );
        let end = Instant::now() + Duration::from_millis(50);
        while let Ok(event) = w
            .events
            .recv_timeout(end.saturating_duration_since(Instant::now()))
        {
            assert!(
                !keyboard_request(&event),
                "one SYN_REPORT produced a duplicate keyboard toggle"
            );
        }
        external_control(false);
        assert!(!ctrl_down());
        expect_quiet(&monitor);
    } else {
        let mut previous = RawDevice::open(p[1].node()).unwrap();
        let next = RawDevice::open(p[0].node()).unwrap();
        // Losing the window during SYN_DROPPED revokes the route. The
        // snapshot cannot resume the old game or authorize its successor.
        overflow(&mut replacement, 1, 22000, -1, &mut |_| {
            x.change_property32(
                PropMode::REPLACE,
                root,
                atom,
                AtomEnum::CARDINAL,
                &[windows[0]],
            )
            .unwrap()
            .check()
            .unwrap();
            x.set_input_focus(InputFocus::PARENT, windows[0], CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
        });
        expect(&w, |event| {
            matches!(
                event,
                InputEvent::OutputLost {
                    generation: 11,
                    reason: OutputLoss::FocusChanged,
                }
            )
        });
        expect_change(&mut previous, 1, 304, 0);
        expect_quiet(&next);
    }
    send(Cmd::Shutdown);
    w.thread.join().unwrap();
    assert!(!held(1));
    elapsed.sort();
    println!(
        "10 handoffs, Fn, 500 axis events us custom={custom} p50={} p95={} p99={} max={}",
        elapsed[249], elapsed[474], elapsed[494], elapsed[499]
    );
}
