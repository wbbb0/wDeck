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
fn expect(w: &InputWorker, f: impl Fn(&InputEvent) -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        let ev = w
            .events
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .unwrap();
        if f(&ev) {
            return;
        }
        match ev {
            InputEvent::OutputLost { .. } | InputEvent::Error { .. } => panic!("{ev:?}"),
            _ => (),
        }
    }
}
#[test]
#[ignore = "requires isolated Linux uinput, Xvfb and WDECK_TEST_UINPUT=1"]
fn kernel_xbox_handoffs() {
    if std::env::var("WDECK_TEST_UINPUT").as_deref() != Ok("1") {
        return;
    }
    // Keep the managed manifest and DISPLAY private while other tests run.
    if std::env::var_os("WDECK_TEST_ROUTE_CHILD").is_none() {
        let runtime = tempfile::tempdir().unwrap();
        let (_x, display) = super::x11::start();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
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
    fs::create_dir(&path).unwrap();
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
    let w = spawn(InputOptions {
        display: Some(std::env::var("DISPLAY").unwrap()),
        devices: s[..2].to_vec(),
        allow_virtual_gamepad: false,
    })
    .unwrap();
    for _ in 0..2 {
        expect(&w, |ev| matches!(ev, InputEvent::DeviceAdded(_)));
    }
    let key = |pressed| E::new(1, 304, pressed);
    let send = |cmd| w.send(cmd).unwrap();
    let active = |wanted: bool| {
        expect(
            &w,
            |e| matches!(e, InputEvent::GamepadState { state, .. } if (*state == PadState::Forwarding) == wanted),
        )
    };
    let held = |i: usize| read[i].get_key_state().unwrap().contains(KeyCode(304));
    let focus = |g: u64, i: usize| {
        let window = windows[i];
        send(Cmd::BeginFocus { generation: g });
        expect(&w, |e| *e == InputEvent::Stopped { generation: g });
        assert!(!held(1 - i));
        x.change_property32(PropMode::REPLACE, root, atom, AtomEnum::CARDINAL, &[window])
            .unwrap()
            .check()
            .unwrap();
        x.set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        send(Cmd::ConfirmFocus {
            generation: g,
            target: Target::Game { window },
            preset: Preset::native(),
            keyboard_capture: None,
        });
        expect(&w, |e| *e == InputEvent::FocusReady { generation: g });
        send(Cmd::RouteGamepad {
            generation: g,
            request: g,
            pad: Some(p[i].clone()),
        });
    };
    let mut elapsed = vec![];
    // Resting Xbox axes need not be exactly zero across a focus handoff.
    xb.emit(&[E::new(3, 0, 639), E::new(3, 1, 95)]).unwrap();
    for g in 1..=10u64 {
        let i = (g as usize - 1) % 2;
        focus(g, i);
        if g > 1 {
            active(false);
            xb.emit(&[key(0)]).unwrap();
        }
        active(true);
        // A residual axis must not be replayed into the newly focused game.
        assert_eq!(read[i].get_abs_state().unwrap()[0].value, 0);
        kb.emit(&[E::new(1, 185, 1)]).unwrap();
        active(false);
        for _ in 0..48 {
            xb.emit(&[key(1), key(0)]).unwrap();
        }
        xb.emit(&[key(1)]).unwrap();
        thread::sleep(Duration::from_millis(10));
        assert!(!held(i));
        xb.emit(&[key(0)]).unwrap();
        kb.emit(&[E::new(1, 185, 0)]).unwrap();
        active(true);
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
        xb.emit(&[E::new(3, 0, 639), key(1)]).unwrap();
        let limit = Instant::now() + Duration::from_secs(1);
        while !held(i) {
            assert!(Instant::now() < limit);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!held(1 - i));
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
            InputEvent::DeviceRemoved { .. } => removed = true,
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
    fs::write(path.join("controller-targets"), fresh).unwrap();
    expect(&w, |ev| matches!(ev, InputEvent::DeviceAdded(_)));
    focus(11, 1);
    active(true);
    replacement.emit(&[key(1)]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !held(1) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!held(0));
    send(Cmd::Shutdown);
    w.thread.join().unwrap();
    assert!(!held(1));
    elapsed.sort();
    println!(
        "10 handoffs, Fn, 500 axis events us p50={} p95={} max={}",
        elapsed[249], elapsed[474], elapsed[499]
    );
}
