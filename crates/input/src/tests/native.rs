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
    use std::os::fd::AsRawFd;
    let mut fds = [crate::wake::readable(monitor.as_raw_fd())];
    crate::wake::wait(&mut fds, Some(Duration::from_secs(2))).unwrap();
    assert_ne!(
        fds[0].revents, 0,
        "missing Xbox change {kind}/{code}={value}"
    );
    let events = monitor
        .fetch_events()
        .unwrap()
        .map(|event| (event.event_type().0, event.code(), event.value()))
        .collect::<Vec<_>>();
    assert_eq!(events, [(kind, code, value), (0, 0, 0)]);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_handoffs() {
    xbox_handoffs(false, false);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_mapped_handoffs() {
    xbox_handoffs(true, false);
}

#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_seat_reissue() {
    xbox_handoffs(true, true);
}

fn xbox_handoffs(mapped: bool, seat: bool) {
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
        let mut preset = if mapped {
            Preset::mapped_xbox()
        } else {
            Preset::native()
        };
        if mapped {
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
            preset,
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
    let overflow = |xb: &mut VirtualDevice, button, stick, hat, during: &mut dyn FnMut()| {
        x.grab_server().unwrap().check().unwrap();
        thread::sleep(Duration::from_millis(100));
        xb.emit(&[key(button), E::new(3, 16, hat)]).unwrap();
        for n in 0..1024 {
            xb.emit(&[E::new(3, 0, n + 1)]).unwrap();
        }
        xb.emit(&[E::new(3, 0, stick)]).unwrap();
        during();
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
            if mapped {
                released.extend([keyboard(0), E::new(3, 2, 0)]);
            }
            xb.emit(&released).unwrap();
        }
        active(true);
        // A residual axis must not be replayed into the newly focused game.
        assert_eq!(read[i].get_abs_state().unwrap()[0].value, 0);
        if !mapped && g == 1 {
            xb.emit(&[key(1)]).unwrap();
            let until = Instant::now() + Duration::from_secs(1);
            while !held(i) {
                assert!(Instant::now() < until);
                thread::sleep(Duration::from_millis(1));
            }
            for (button, stick, hat) in [(1, 23111, -1), (0, 0, 0)] {
                overflow(&mut xb, button, stick, hat, &mut || {});
                let until = Instant::now() + Duration::from_secs(2);
                loop {
                    for event in w.events.try_iter() {
                        assert!(
                            !matches!(
                                event,
                                InputEvent::DeviceRemoved { .. }
                                    | InputEvent::DeviceAdded(_)
                                    | InputEvent::OutputLost { .. }
                                    | InputEvent::GamepadState { .. }
                            ),
                            "native Xbox overrun interrupted the route: {event:?}"
                        );
                    }
                    let axes = read[i].get_abs_state().unwrap();
                    if axes[0].value == stick && axes[16].value == hat && held(i) == (button != 0) {
                        break;
                    }
                    assert!(Instant::now() < until, "Xbox state was not reconciled");
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(!held(1 - i));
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
                if mapped {
                    let expected = if down {
                        PadState::MappedFunctionLayer
                    } else {
                        PadState::Forwarding
                    };
                    expect(
                        &w,
                        |e| matches!(e, InputEvent::GamepadState { state, .. } if *state == expected),
                    );
                }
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
            if mapped {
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
            xb.emit(&[E::new(3, 17, -1)]).unwrap();
            expect(&w, |e| {
                matches!(
                    e,
                    InputEvent::System {
                        action: SystemAction::ToggleKeyboard,
                        ..
                    } | InputEvent::MappedSystem {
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
            use std::os::fd::AsRawFd;
            let taps: &[usize] = if mapped { &[1] } else { &[0, 1, 128] };
            for &taps in taps {
                if taps == 0 {
                    kb.emit(&[E::new(1, 185, 1)]).unwrap();
                }
                let monitor = RawDevice::open(p[i].node()).unwrap();
                overflow(&mut xb, 1, 23111, -1, &mut || {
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
                let mut fds = [crate::wake::readable(monitor.as_raw_fd())];
                crate::wake::wait(&mut fds, Some(Duration::ZERO)).unwrap();
                assert_eq!(fds[0].revents, 0, "Fn overrun leaked a gamepad report");
            }
        }
        if mapped && g == 1 {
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
            measure(|value| xb.emit(&[E::new(3, 0, value)]).unwrap());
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
        if mapped {
            pressed.extend([keyboard(1), E::new(3, 2, 193)]);
        }
        xb.emit(&pressed).unwrap();
        let limit = Instant::now() + Duration::from_secs(1);
        while !held(i) {
            assert!(Instant::now() < limit);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!held(1 - i));
        if mapped {
            assert!(keys_down(), "mapped chord did not arrive");
            assert_eq!(read[i].get_abs_state().unwrap()[2].value, 193);
        }
    }
    if mapped {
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
    replacement.emit(&[key(1)]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !held(1) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!held(0));
    if mapped {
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
        replacement.emit(&[keyboard(1), key(1), mouse(1)]).unwrap();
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
    }
    send(Cmd::Shutdown);
    w.thread.join().unwrap();
    assert!(!held(1));
    elapsed.sort();
    println!(
        "10 handoffs, Fn, 500 axis events us mapped={mapped} p50={} p95={} p99={} max={}",
        elapsed[249], elapsed[474], elapsed[494], elapsed[499]
    );
}

// Used by the identical baseline and candidate fixtures. Linux reports
// thread CPU runtime in nanoseconds and process CPU in clock ticks.
fn counters() -> (u64, u64, u64) {
    let process = fs::read_to_string("/proc/self/stat").unwrap();
    let process: Vec<_> = process
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let cpu = process[11].parse::<u64>().unwrap() + process[12].parse::<u64>().unwrap();
    let task = fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .find(|entry| {
            fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|name| name.trim() == "wdeck-input")
        })
        .unwrap()
        .path();
    let sched = fs::read_to_string(task.join("schedstat")).unwrap();
    let runtime = sched.split_whitespace().next().unwrap().parse().unwrap();
    let stat = fs::read_to_string(task.join("status")).unwrap();
    let wakes = stat
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    (cpu, runtime, wakes)
}

fn measure(mut emit: impl FnMut(i32)) {
    let report = |phase, start: (u64, u64, u64), end: (u64, u64, u64), elapsed: Duration| {
        println!(
            "input cpu phase={phase} elapsed_ms={} proc_cpu_ticks={} worker_cpu_us={} worker_voluntary={}",
            elapsed.as_millis(), end.0 - start.0, (end.1 - start.1) / 1000, end.2 - start.2,
        );
    };
    thread::sleep(Duration::from_millis(250));
    let before = counters();
    let started = Instant::now();
    thread::sleep(Duration::from_secs(5));
    report("idle", before, counters(), started.elapsed());
    let before = counters();
    let started = Instant::now();
    for n in 1..=1250 {
        emit(7000 + n % 300);
        thread::sleep(
            (started + Duration::from_millis(n as u64 * 4))
                .saturating_duration_since(Instant::now()),
        );
    }
    report("axis", before, counters(), started.elapsed());
}
