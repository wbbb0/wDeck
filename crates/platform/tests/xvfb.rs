#![cfg(unix)]

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command as Process, Stdio},
    thread,
    time::{Duration, Instant},
};
use wdeck_platform::{spawn, Command, Event, LayerMode, Platform, Shortcut};
use x11rb::{
    connection::Connection,
    protocol::{
        shape::{ConnectionExt as _, SK},
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, InputFocus, MapState,
            PropMode, Window, WindowClass,
        },
        xtest::ConnectionExt as _,
        Event as XEvent,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    COPY_DEPTH_FROM_PARENT, CURRENT_TIME,
};

struct Server {
    child: Child,
    display: String,
}

impl Server {
    fn start() -> Self {
        let mut child = Process::new("Xvfb")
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
            .expect("Xvfb must be installed");
        let mut display = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut display)
            .unwrap();
        let number: u16 = match display.trim().parse() {
            Ok(number) => number,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "Xvfb did not open a private display. Check that /tmp/.X11-unix allows sockets: {error}"
                );
            }
        };
        Self {
            child,
            display: format!(":{number}"),
        }
    }

    fn connect(&self) -> (RustConnection, Window) {
        let (connection, screen) = x11rb::connect(Some(&self.display)).unwrap();
        let root = connection.setup().roots[screen].root;
        (connection, root)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn atom(connection: &RustConnection, name: &[u8]) -> Atom {
    connection
        .intern_atom(false, name)
        .unwrap()
        .reply()
        .unwrap()
        .atom
}

fn set(connection: &RustConnection, window: Window, name: &[u8], values: &[u32]) {
    connection
        .change_property32(
            PropMode::REPLACE,
            window,
            atom(connection, name),
            AtomEnum::CARDINAL,
            values,
        )
        .unwrap()
        .check()
        .unwrap();
}

fn get(connection: &RustConnection, window: Window, name: &[u8]) -> Vec<u32> {
    connection
        .get_property(false, window, atom(connection, name), AtomEnum::ANY, 0, 64)
        .unwrap()
        .reply()
        .unwrap()
        .value32()
        .into_iter()
        .flatten()
        .collect()
}

fn window(connection: &RustConnection, root: Window, name: &[u8], mapped: bool) -> Window {
    let id = connection.generate_id().unwrap();
    connection
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            id,
            root,
            30,
            30,
            350,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(
                EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE,
            ),
        )
        .unwrap()
        .check()
        .unwrap();
    set(connection, id, b"_NET_WM_PID", &[std::process::id()]);
    connection
        .change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            name,
        )
        .unwrap()
        .check()
        .unwrap();
    connection
        .change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"fixture\0Fixture\0",
        )
        .unwrap()
        .check()
        .unwrap();
    connection
        .change_property32(
            PropMode::REPLACE,
            id,
            atom(connection, b"WM_PROTOCOLS"),
            AtomEnum::ATOM,
            &[atom(connection, b"WM_DELETE_WINDOW")],
        )
        .unwrap()
        .check()
        .unwrap();
    if mapped {
        connection.map_window(id).unwrap().check().unwrap();
    }
    id
}

#[track_caller]
fn wait_event(platform: &Platform, mut accept: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut history = Vec::new();
    loop {
        match platform
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(event) if accept(&event) => return event,
            Ok(event) => history.push(event),
            Err(error) => panic!("waiting for platform event: {error}; saw {history:?}"),
        }
    }
}

fn wait_x11(connection: &RustConnection, accept: impl Fn(&XEvent) -> bool) -> XEvent {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        while let Some(event) = connection.poll_for_event().unwrap() {
            if accept(&event) {
                return event;
            }
        }
        assert!(
            Instant::now() < deadline,
            "expected X11 event was not delivered"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn focus(connection: &RustConnection, window: Window) {
    connection
        .set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
}

fn keycode(connection: &RustConnection, symbol: u32) -> u8 {
    let setup = connection.setup();
    let first = setup.min_keycode;
    let response = connection
        .get_keyboard_mapping(first, setup.max_keycode - first + 1)
        .unwrap()
        .reply()
        .unwrap();
    first
        + response
            .keysyms
            .chunks_exact(usize::from(response.keysyms_per_keycode))
            .position(|level| level.contains(&symbol))
            .unwrap() as u8
}

fn key(connection: &RustConnection, code: u8, pressed: bool) {
    connection
        .xtest_fake_input(if pressed { 2 } else { 3 }, code, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
}

#[test]
#[ignore = "requires a local Xvfb executable; launches a private display"]
fn x11_focus_layer_close_and_shortcut() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let first = window(&connection, root, b"first", true);
    let second = window(&connection, root, b"second", true);
    let overlay = window(&connection, root, b"overlay", false);
    let platform = spawn(Some(server.display.clone())).unwrap();
    let Event::Windows(windows) = wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.len() == 3),
    ) else {
        unreachable!()
    };
    let info = windows.iter().find(|info| info.window == first).unwrap();
    assert_eq!(info.title, "first");
    assert_eq!(info.class, "Fixture");
    assert_eq!(info.pid, std::process::id());
    assert!(info.pid_verified);
    assert!(info.start_time.is_some());
    assert!(info.supports_delete);

    let codes = [keycode(&connection, 0xffc6), keycode(&connection, 0xffc7)];
    for generation in 1..=104 {
        let index = (generation % 2) as usize;
        let window = [first, second][index];
        platform
            .commands
            .send(Command::Focus {
                generation,
                window,
                app_id: 100 + index as u32,
            })
            .unwrap();
        wait_event(&platform, |event| {
            event == &Event::Focused { generation, window }
        });
        assert_eq!(
            connection.get_input_focus().unwrap().reply().unwrap().focus,
            window
        );
        key(&connection, codes[index], true);
        key(&connection, codes[index], false);
        let XEvent::KeyPress(press) =
            wait_x11(&connection, |event| matches!(event, XEvent::KeyPress(_)))
        else {
            unreachable!()
        };
        let XEvent::KeyRelease(release) =
            wait_x11(&connection, |event| matches!(event, XEvent::KeyRelease(_)))
        else {
            unreachable!()
        };
        assert_eq!(
            (press.event, press.detail, release.event, release.detail),
            (window, codes[index], window, codes[index])
        );
    }

    focus(&connection, second);
    wait_event(&platform, |event| {
        event
            == &Event::ExternalFocus {
                window: Some(second),
            }
    });
    for (generation, mode, expected) in [
        (105, LayerMode::Active, overlay),
        (106, LayerMode::Passthrough, first),
        (107, LayerMode::Active, overlay),
        (108, LayerMode::Hidden, first),
    ] {
        platform
            .commands
            .send(Command::Layer {
                generation,
                window: overlay,
                base: first,
                app_id: 100,
                mode,
            })
            .unwrap();
        wait_event(&platform, |event| {
            event
                == &Event::Focused {
                    generation,
                    window: expected,
                }
        });
        let attrs = connection
            .get_window_attributes(overlay)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(
            attrs.map_state == MapState::VIEWABLE,
            mode != LayerMode::Hidden
        );
        let shape = connection
            .shape_get_rectangles(overlay, SK::INPUT)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(shape.rectangles.is_empty(), mode == LayerMode::Passthrough);
        if mode == LayerMode::Passthrough {
            assert_eq!(pointer_click(&connection, root), first);
        }
    }

    let control = keycode(&connection, 0xffe3);
    let alt = keycode(&connection, 0xffe9);
    for (symbol, mods, shortcut) in [
        (b'q' as u32, vec![control, alt], Shortcut::Quick),
        (0xff09, vec![alt], Shortcut::Switcher),
        (b'h' as u32, vec![control, alt], Shortcut::Home),
        (0xff51, vec![control, alt], Shortcut::Previous),
    ] {
        for &modifier in &mods {
            key(&connection, modifier, true);
        }
        let code = keycode(&connection, symbol);
        key(&connection, code, true);
        key(&connection, code, false);
        for &modifier in mods.iter().rev() {
            key(&connection, modifier, false);
        }
        wait_event(&platform, |event| {
            if matches!(event, Event::Shortcut(_)) {
                assert_eq!(event, &Event::Shortcut(shortcut));
            }
            event == &Event::Shortcut(shortcut)
        });
    }

    platform
        .commands
        .send(Command::Close {
            window: first,
            pid: 0,
        })
        .unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Error(message) if message.contains("recorded process")),
    );
    platform
        .commands
        .send(Command::Close {
            window: first,
            pid: std::process::id(),
        })
        .unwrap();
    let XEvent::ClientMessage(event) = wait_x11(&connection, |event| {
        matches!(event, XEvent::ClientMessage(_))
    }) else {
        unreachable!()
    };
    assert_eq!(event.window, first);
    assert_eq!(event.type_, atom(&connection, b"WM_PROTOCOLS"));
    assert_eq!(
        event.data.as_data32()[0],
        atom(&connection, b"WM_DELETE_WINDOW")
    );

    connection.destroy_window(first).unwrap().check().unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if !windows.iter().any(|info| info.window == first)),
    );
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

#[test]
#[ignore = "requires a local Xvfb executable; Gamescope properties are simulated"]
fn gamescope_contract_checks_keyboard_base_and_graphics_identity() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let first = window(&connection, root, b"first", true);
    let second = window(&connection, root, b"second", true);
    let overlay = window(&connection, root, b"overlay", false);
    set(
        &connection,
        root,
        b"GAMESCOPE_FOCUSABLE_WINDOWS",
        &[first, second],
    );
    set(&connection, root, b"GAMESCOPE_FOCUSED_WINDOW", &[first]);
    set(&connection, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[10]);
    set(&connection, root, b"GAMESCOPECTRL_BASELAYER_APPID", &[10]);
    set(
        &connection,
        root,
        b"GAMESCOPECTRL_BASELAYER_WINDOW",
        &[first],
    );
    set(&connection, first, b"STEAM_GAME", &[10]);
    focus(&connection, first);
    let platform = spawn(Some(server.display.clone())).unwrap();
    wait_event(&platform, |event| {
        event
            == &Event::ExternalFocus {
                window: Some(first),
            }
    });

    platform
        .commands
        .send(Command::Focus {
            generation: 1,
            window: first,
            app_id: 20,
        })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Failed { generation: 1, .. })
    });
    assert_eq!(get(&connection, first, b"STEAM_GAME"), [10]);

    platform
        .commands
        .send(Command::Focus {
            generation: 2,
            window: second,
            app_id: 20,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while get(&connection, root, b"GAMESCOPECTRL_BASELAYER_WINDOW") != [second] {
        assert!(
            Instant::now() < deadline,
            "Gamescope focus request was not written"
        );
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(get(&connection, second, b"STEAM_GAME"), [20]);
    focus(&connection, second);
    let deadline = Instant::now() + Duration::from_millis(30);
    while let Ok(event) = platform
        .events
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        assert_ne!(
            event,
            Event::Focused {
                generation: 2,
                window: second
            }
        );
    }
    let control = keycode(&connection, 0xffe3);
    let alt = keycode(&connection, 0xffe9);
    let left = keycode(&connection, 0xff51);
    let inventory = atom(&connection, b"GAMESCOPE_FOCUSABLE_WINDOWS");
    let focused_window = atom(&connection, b"GAMESCOPE_FOCUSED_WINDOW");
    let graphics = atom(&connection, b"GAMESCOPE_FOCUSED_APP_GFX");
    connection.xtest_get_version(2, 2).unwrap().reply().unwrap();
    for _ in 0..128 {
        connection
            .change_property32(
                PropMode::REPLACE,
                root,
                inventory,
                AtomEnum::CARDINAL,
                &[first, second],
            )
            .unwrap()
            .ignore_error();
    }
    // Submit the graphics identity, window dirtiness and next shortcut in one
    // flush so the actor can receive the focus and shortcut together.
    for (property, value) in [(focused_window, second), (graphics, 20)] {
        connection
            .change_property32(
                PropMode::REPLACE,
                root,
                property,
                AtomEnum::CARDINAL,
                &[value],
            )
            .unwrap()
            .ignore_error();
    }
    connection
        .change_property8(
            PropMode::REPLACE,
            second,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"renamed",
        )
        .unwrap()
        .ignore_error();
    for (kind, code) in [
        (2, control),
        (2, alt),
        (2, left),
        (3, left),
        (3, alt),
        (3, control),
    ] {
        connection
            .xtest_fake_input(kind, code, 0, 0, 0, 0, 0)
            .unwrap()
            .ignore_error();
    }
    connection.flush().unwrap();
    let mut focus_seen = false;
    let mut shortcut_seen = false;
    let mut rename_seen = false;
    wait_event(&platform, |event| {
        match event {
            Event::Focused {
                generation: 2,
                window,
            } => {
                assert_eq!(*window, second);
                focus_seen = true;
            }
            Event::Shortcut(Shortcut::Previous) => {
                assert!(focus_seen, "shortcut seen before focus confirmation");
                shortcut_seen = true;
            }
            Event::Windows(windows) => {
                rename_seen |= windows
                    .iter()
                    .any(|window| window.window == second && window.title == "renamed")
            }
            _ => (),
        }
        focus_seen && shortcut_seen && rename_seen
    });

    platform
        .commands
        .send(Command::Layer {
            generation: 3,
            window: overlay,
            base: second,
            app_id: 20,
            mode: LayerMode::Active,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while get(&connection, overlay, b"STEAM_INPUT_FOCUS") != [1] {
        assert!(
            Instant::now() < deadline,
            "Gamescope input layer was not activated"
        );
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        get(&connection, overlay, b"GAMESCOPE_EXTERNAL_OVERLAY"),
        [0]
    );
    assert_eq!(
        get(&connection, overlay, b"_NET_WM_WINDOW_OPACITY"),
        [u32::MAX]
    );
    assert_eq!(get(&connection, overlay, b"STEAM_OVERLAY"), [1]);
    focus(&connection, overlay);
    wait_event(&platform, |event| {
        event
            == &Event::Focused {
                generation: 3,
                window: overlay,
            }
    });
    set(&connection, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[10]);
    wait_event(&platform, |event| {
        event
            == &Event::ExternalFocus {
                window: Some(overlay),
            }
    });

    platform
        .commands
        .send(Command::Layer {
            generation: 4,
            window: overlay,
            base: second,
            app_id: 20,
            mode: LayerMode::Passthrough,
        })
        .unwrap();
    set(&connection, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[20]);
    focus(&connection, second);
    wait_event(&platform, |event| {
        event
            == &Event::Focused {
                generation: 4,
                window: second,
            }
    });
    assert_eq!(get(&connection, overlay, b"STEAM_INPUT_FOCUS"), [0]);
    assert_eq!(pointer_click(&connection, root), second);

    // Even a failed request to restore a vanished base must relinquish the overlay.
    connection.destroy_window(second).unwrap().check().unwrap();
    platform
        .commands
        .send(Command::Layer {
            generation: 5,
            window: overlay,
            base: second,
            app_id: 20,
            mode: LayerMode::Hidden,
        })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Failed { generation: 5, .. })
    });
    assert_eq!(
        connection
            .get_window_attributes(overlay)
            .unwrap()
            .reply()
            .unwrap()
            .map_state,
        MapState::VIEWABLE
    );
    assert_eq!(get(&connection, overlay, b"_NET_WM_WINDOW_OPACITY"), [0]);
    assert_eq!(get(&connection, overlay, b"STEAM_INPUT_FOCUS"), [0]);
    assert_eq!(get(&connection, overlay, b"STEAM_OVERLAY"), [1]);
    assert_eq!(
        get(&connection, overlay, b"GAMESCOPE_EXTERNAL_OVERLAY"),
        [0]
    );
    assert!(get(&connection, overlay, b"STEAM_GAME").is_empty());
    assert!(connection
        .shape_get_rectangles(overlay, SK::INPUT)
        .unwrap()
        .reply()
        .unwrap()
        .rectangles
        .is_empty());

    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
    assert_eq!(
        get(&connection, root, b"GAMESCOPECTRL_BASELAYER_APPID"),
        [10]
    );
    assert_eq!(
        get(&connection, root, b"GAMESCOPECTRL_BASELAYER_WINDOW"),
        [first]
    );
    assert!(get(&connection, overlay, b"STEAM_INPUT_FOCUS").is_empty());
}

#[test]
#[ignore = "requires a local Xvfb executable; launches a private display"]
fn gamescope_focus_confirmation_during_window_inventory_bursts() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let first = window(&connection, root, b"first", true);
    let second = window(&connection, root, b"second", true);
    let mut visible = vec![first, second];
    for _ in 0..62 {
        visible.push(window(&connection, root, b"catalog", true));
    }
    set(&connection, first, b"STEAM_GAME", &[10]);
    set(&connection, second, b"STEAM_GAME", &[20]);
    set(&connection, root, b"GAMESCOPE_FOCUSABLE_WINDOWS", &visible);
    set(&connection, root, b"GAMESCOPE_FOCUSED_WINDOW", &[first]);
    set(&connection, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[10]);
    focus(&connection, first);
    let platform = spawn(Some(server.display.clone())).unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.len() == visible.len()),
    );

    let inventory = atom(&connection, b"GAMESCOPE_FOCUSABLE_WINDOWS");
    let base = atom(&connection, b"GAMESCOPECTRL_BASELAYER_WINDOW");
    let active = atom(&connection, b"GAMESCOPE_FOCUSED_WINDOW");
    let graphics = atom(&connection, b"GAMESCOPE_FOCUSED_APP_GFX");
    let write = |property, data: &[u32]| {
        connection
            .change_property32(PropMode::REPLACE, root, property, AtomEnum::CARDINAL, data)
            .unwrap()
            .ignore_error();
    };
    let mut timings = Vec::new();
    for generation in 1..=100 {
        let (target, app_id) = if generation % 2 == 1 {
            (second, 20)
        } else {
            (first, 10)
        };
        for _ in 0..24 {
            write(inventory, &visible);
        }
        connection.flush().unwrap();
        let start = Instant::now();
        platform
            .commands
            .send(Command::Focus {
                generation,
                window: target,
                app_id,
            })
            .unwrap();
        let deadline = start + Duration::from_secs(2);
        loop {
            let value = connection
                .get_property(false, root, base, AtomEnum::CARDINAL, 0, 1)
                .unwrap()
                .reply()
                .unwrap()
                .value32()
                .and_then(|mut words| words.next());
            if value == Some(target) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "focus command stalled at generation {generation}"
            );
            thread::sleep(Duration::from_micros(250));
        }
        write(active, &[target]);
        write(graphics, &[app_id]);
        for _ in 0..24 {
            write(inventory, &visible);
        }
        focus(&connection, target);
        wait_event(&platform, |event| {
            *event
                == Event::Focused {
                    generation,
                    window: target,
                }
        });
        timings.push(start.elapsed());
    }
    timings.sort_unstable();
    eprintln!(
        "100 focus exchanges with 48 inventory updates each: p50={:?} p95={:?} p99={:?}",
        timings[49], timings[94], timings[98]
    );
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

fn pointer_click(connection: &RustConnection, root: Window) -> Window {
    connection
        .xtest_fake_input(6, 0, 0, root, 80, 80, 0)
        .unwrap()
        .check()
        .unwrap();
    connection
        .xtest_fake_input(4, 1, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    connection
        .xtest_fake_input(5, 1, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    let XEvent::ButtonPress(event) =
        wait_x11(connection, |event| matches!(event, XEvent::ButtonPress(_)))
    else {
        unreachable!()
    };
    event.event
}
