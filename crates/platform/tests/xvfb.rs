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
    window_at(connection, root, id, name, mapped);
    id
}

fn window_at(connection: &RustConnection, root: Window, id: Window, name: &[u8], mapped: bool) {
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
}

#[test]
#[ignore = "requires a local Xvfb executable"]
fn checked_close_rejects_same_client_reuse_before_and_after_retirement() {
    for queued in [true, false] {
        let server = Server::start();
        let (c, root) = server.connect();
        let home = window(&c, root, b"home", true);
        let target = window(&c, root, b"target", true);
        let platform = wdeck_platform::spawn_with_focus(
            Some(server.display.clone()),
            wdeck_platform::FocusControl::SessionOwner,
        )
        .unwrap();
        let Event::Windows(windows) = wait_event(&platform, |e| matches!(e, Event::Windows(_)))
        else {
            unreachable!()
        };
        let info = windows.iter().find(|w| w.window == target).unwrap();
        platform
            .commands
            .send(Command::Focus {
                generation: 1,
                window: home,
                app_id: 0,
            })
            .unwrap();
        wait_event(&platform, |e| {
            matches!(e, Event::Focused { generation: 1, .. })
        });
        let ticket = wdeck_platform::CheckedClose::new(|| true);
        let send = || {
            platform
                .commands
                .send(Command::CheckedClose {
                    generation: 1,
                    window: target,
                    lifetime: info.lifetime,
                    pid: info.pid,
                    start_time: info.start_time.unwrap(),
                    request: ticket.clone(),
                })
                .unwrap()
        };
        c.grab_server().unwrap().check().unwrap();
        if queued {
            // Let the actor begin the old command while X replies are paused.
            send();
            thread::sleep(Duration::from_millis(40));
        }
        c.destroy_window(target).unwrap().check().unwrap();
        window_at(&c, root, target, b"target", true);
        c.ungrab_server().unwrap().check().unwrap();
        if !queued {
            wait_event(&platform, |e| {
                matches!(e,Event::WindowChanges{changes,windows,..}
                if changes.retired.contains(&target) && windows.iter().any(|w|w.window==target && w.mapped))
            });
            send();
        }
        let until = Instant::now() + Duration::from_secs(2);
        while ticket.result().is_none() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ticket.result(), Some(false), "queued={queued}");
        while let Some(event) = c.poll_for_event().unwrap() {
            assert!(!matches!(event,XEvent::ClientMessage(m) if m.window==target));
        }
        platform.commands.send(Command::Shutdown).unwrap();
        platform.thread.join().unwrap();
    }
}

#[test]
#[ignore = "requires a local Xvfb executable"]
fn owner_verification_includes_a_newly_mapped_modal() {
    let server = Server::start();
    let (c, root) = server.connect();
    let base = window(&c, root, b"base", true);
    let modal = window(&c, root, b"dialog", false);
    let platform = wdeck_platform::spawn_with_focus(
        Some(server.display.clone()),
        wdeck_platform::FocusControl::SessionOwner,
    )
    .unwrap();
    platform
        .commands
        .send(Command::Focus {
            generation: 1,
            window: base,
            app_id: 0,
        })
        .unwrap();
    wait_event(&platform, |e| {
        matches!(e, Event::Focused { generation: 1, .. })
    });
    c.change_property32(
        PropMode::REPLACE,
        modal,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[base],
    )
    .unwrap()
    .check()
    .unwrap();
    c.change_property32(
        PropMode::REPLACE,
        modal,
        atom(&c, b"_NET_WM_STATE"),
        AtomEnum::ATOM,
        &[atom(&c, b"_NET_WM_STATE_MODAL")],
    )
    .unwrap()
    .check()
    .unwrap();
    c.map_window(modal).unwrap().check().unwrap();
    platform
        .commands
        .send(Command::VerifyFocus { generation: 1 })
        .unwrap();
    let Event::FocusVerified { windows, .. } = wait_event(&platform, |e| {
        matches!(e, Event::FocusVerified { generation: 1, .. })
    }) else {
        unreachable!()
    };
    assert_eq!(windows[0].window, base);
    assert!(windows
        .iter()
        .any(|w| w.window == modal && w.modal && w.mapped && w.transient_for == Some(base)));
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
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

#[test]
#[ignore = "requires a private Xvfb display with XRes"]
fn window_renames_keep_inventory_and_detect_identity_changes() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let renamed = window(&connection, root, b"legacy", true);
    let other = window(&connection, root, b"unrelated", true);
    let modern = atom(&connection, b"_NET_WM_NAME");
    let utf8 = atom(&connection, b"UTF8_STRING");
    let platform = spawn(Some(server.display.clone())).unwrap();
    let snapshot = |title: &str| {
        let Event::Windows(windows) = wait_event(&platform, |event| {
            matches!(event, Event::Windows(windows) if windows.len() == 2
                && windows.iter().any(|info| info.window == renamed && info.title == title))
        }) else {
            unreachable!()
        };
        windows
    };
    let mut expected = snapshot("legacy");
    let index = expected
        .iter()
        .position(|info| info.window == renamed)
        .unwrap();
    assert_eq!(expected[index].pid, std::process::id());
    assert!(expected[index].pid_verified && expected[index].mapped);
    assert!(expected[index].start_time.is_some());
    assert!(expected.iter().any(|info| info.window == other));

    let set_name = |property: Atom, kind: Atom, value: &[u8]| {
        connection
            .change_property8(PropMode::REPLACE, renamed, property, kind, value)
            .unwrap()
            .check()
            .unwrap();
    };
    for revision in 0..12 {
        let name = format!("标题 {revision}");
        set_name(
            AtomEnum::WM_NAME.into(),
            AtomEnum::STRING.into(),
            b"legacy fallback",
        );
        set_name(modern, utf8, name.as_bytes());
        expected[index].title = name.clone();
        assert_eq!(snapshot(&name), expected);
    }

    connection
        .delete_property(renamed, modern)
        .unwrap()
        .check()
        .unwrap();
    expected[index].title = "legacy fallback".into();
    assert_eq!(snapshot("legacy fallback"), expected);

    connection
        .delete_property(renamed, AtomEnum::WM_NAME.into())
        .unwrap()
        .check()
        .unwrap();
    expected[index].title.clear();
    assert_eq!(snapshot(""), expected);

    let other_pid = std::process::id() + 1;
    set(&connection, renamed, b"_NET_WM_PID", &[other_pid]);
    set_name(modern, utf8, b"identity changed");
    let changed = snapshot("identity changed");
    assert_eq!(changed[index].pid, other_pid);
    assert!(!changed[index].pid_verified);

    connection.destroy_window(renamed).unwrap().check().unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.len() == 1 && windows[0].window == other),
    );
    let later = window(&connection, root, b"new window", true);
    wait_event(&platform, |event| {
        matches!(event, Event::Windows(windows) if windows.iter().any(|info| {
            info.window == later && info.title == "new window" && info.mapped && info.pid_verified
        }))
    });
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

#[test]
#[ignore = "requires a private Xvfb display with XRes"]
fn only_proven_untyped_main_windows_can_opt_into_preview() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let main = window(&connection, root, b"legacy-game", true);
    let menu = window(&connection, root, b"menu", true);
    let transient = window(&connection, root, b"transient", true);
    let steam = window(&connection, root, b"steam", true);
    let overlay = window(&connection, root, b"overlay", true);
    let malformed = window(&connection, root, b"malformed", true);

    connection
        .delete_property(menu, atom(&connection, b"WM_PROTOCOLS"))
        .unwrap()
        .check()
        .unwrap();
    connection
        .change_property32(
            PropMode::REPLACE,
            transient,
            atom(&connection, b"WM_TRANSIENT_FOR"),
            AtomEnum::WINDOW,
            &[root],
        )
        .unwrap()
        .check()
        .unwrap();
    set(&connection, steam, b"STEAM_GAME", &[769]);
    set(&connection, overlay, b"STEAM_OVERLAY", &[1]);
    set(&connection, malformed, b"_NET_WM_WINDOW_TYPE", &[0]);

    let platform = spawn(Some(server.display.clone())).unwrap();
    let Event::Windows(windows) = wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.len() == 6),
    ) else {
        unreachable!();
    };
    for w in &windows {
        assert!(w.pid_verified);
        assert!(!w.previewable(), "unexpected explicit preview for {w:?}");
        assert_eq!(w.previewable_with_implicit(true), w.window == main, "{w:?}");
    }
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

#[test]
#[ignore = "requires a local Xvfb executable with XRes"]
fn nested_close_only_reaches_the_verified_focused_child() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let id = window(&connection, root, b"nested", true);
    let _other = window(&connection, root, b"dialog", true);
    focus(&connection, id);
    let pid = std::process::id();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start: u64 = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let request = |name: &str, tick| wdeck_platform::close_inner_window(name, &[(pid, tick)]);
    assert!(request("host:0", start).is_err());
    assert!(request(&server.display, start + 1).is_err());
    request(&server.display, start).unwrap();
    wait_x11(&connection, |event| {
        matches!(event, XEvent::ClientMessage(e)
        if e.window==id && e.data.as_data32()[0] == atom(&connection, b"WM_DELETE_WINDOW"))
    });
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
            if let Event::Sidebar(press) = event {
                assert_eq!(shortcut, Shortcut::Quick);
                assert!(press.earliest <= press.latest && press.latest <= Instant::now());
                assert!(press.gesture != 0 && press.generation != 0);
                return true;
            }
            if matches!(event, Event::Shortcut(_)) {
                assert_ne!(shortcut, Shortcut::Quick, "missing X11 press evidence");
                assert_eq!(event, &Event::Shortcut(shortcut));
            }
            event == &Event::Shortcut(shortcut)
        });
    }

    platform
        .commands
        .send(Command::Close {
            window: first,
            lifetime: info.lifetime,
            pid: std::process::id(),
            start_time: info.start_time.unwrap() + 1,
        })
        .unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Error(message) if message.contains("recorded process")),
    );
    let ticket = wdeck_platform::CheckedClose::new(|| false);
    platform
        .commands
        .send(Command::CheckedClose {
            generation: 108,
            window: first,
            lifetime: info.lifetime,
            pid: std::process::id(),
            start_time: info.start_time.unwrap(),
            request: ticket.clone(),
        })
        .unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::CloseRejected(rejected) if rejected == &ticket),
    );
    assert_eq!(ticket.result(), Some(false));
    let sent = wdeck_platform::CheckedClose::new(|| true);
    platform
        .commands
        .send(Command::CheckedClose {
            request: sent.clone(),
            generation: 108,
            window: first,
            lifetime: info.lifetime,
            pid: std::process::id(),
            start_time: info.start_time.unwrap(),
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
fn gamescope_untagged_windows_borrow_only_a_display_identity() {
    use wdeck_platform::{spawn_with_focus, FocusControl};
    let server = Server::start();
    let (c, root) = server.connect();
    let game = b"STEAM_GAME";
    let app = b"GAMESCOPECTRL_BASELAYER_APPID";
    let win = b"GAMESCOPECTRL_BASELAYER_WINDOW";
    let home = window(&c, root, b"home", true);
    let first = window(&c, root, b"first", true);
    let second = window(&c, root, b"second", true);
    let third = window(&c, root, b"third", true);
    c.change_property32(
        PropMode::REPLACE,
        first,
        atom(&c, b"_NET_WM_WINDOW_TYPE"),
        AtomEnum::ATOM,
        &[atom(&c, b"_NET_WM_WINDOW_TYPE_NORMAL")],
    )
    .unwrap()
    .check()
    .unwrap();
    set(&c, home, game, &[0x4000_0000]);
    set(&c, root, b"GAMESCOPE_FOCUSED_WINDOW", &[home]);
    set(&c, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[0x4000_0000]);
    focus(&c, home);
    let platform =
        spawn_with_focus(Some(server.display.clone()), FocusControl::SessionOwner).unwrap();
    wait_event(
        &platform,
        |e| matches!(e, Event::Windows(w) if w.len() == 4),
    );
    let switch = |generation, window, app_id| {
        platform
            .commands
            .send(Command::Focus {
                generation,
                window,
                app_id,
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while get(&c, root, win) != [window] || app_id != 0 && get(&c, root, app) != [app_id] {
            assert!(Instant::now() < deadline, "no base request for {window}");
            thread::sleep(Duration::from_millis(1));
        }
        let display_id = get(&c, window, game)[0];
        assert_ne!(display_id, 0);
        assert_eq!(get(&c, root, app), [display_id]);
        set(&c, root, b"GAMESCOPE_FOCUSED_WINDOW", &[window]);
        set(&c, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[display_id]);
        focus(&c, window);
        wait_event(&platform, |e| *e == Event::Focused { generation, window });
        platform
            .commands
            .send(Command::VerifyFocus { generation })
            .unwrap();
        wait_event(&platform, |e| {
            matches!(e, Event::FocusVerified {generation:g, windows}
            if *g == generation && windows[0].app_id == app_id)
        });
        display_id
    };
    let a = switch(1, first, 0);
    assert_ne!(a, 0x4000_0000);
    let b = switch(2, second, 0);
    assert_ne!(a, b);
    assert_eq!(switch(3, first, 0), a);
    platform.commands.send(Command::Scan).unwrap();
    wait_event(&platform, |e| {
        matches!(e, Event::Windows(w)
        if w.iter().filter(|w| [first, second].contains(&w.window) && w.app_id == 0).count() == 2)
    });

    // A late launch census supplies a real task ID. No temporary ID may
    // be mistaken for a conflicting Steam game in either inventory.
    assert_eq!(switch(4, first, 42), 42);
    c.unmap_window(second).unwrap().check().unwrap();
    wait_event(&platform, |e| {
        matches!(e, Event::WindowChanges {changes, ..}
        if changes.retired.contains(&second))
    });
    assert!(get(&c, second, game).is_empty());
    c.map_window(second).unwrap().check().unwrap();
    wait_event(&platform, |e| {
        matches!(e, Event::WindowChanges {changes, ..}
        if changes.mapped.contains(&second))
    });
    switch(5, second, 0);
    set(&c, second, game, &[98]);
    wait_event(&platform, |e| {
        matches!(e, Event::Windows(w)
        if w.iter().any(|w| w.window == second && w.app_id == 98))
    });
    platform
        .commands
        .send(Command::Focus {
            generation: 6,
            window: second,
            app_id: 99,
        })
        .unwrap();
    wait_event(&platform, |e| {
        matches!(e, Event::Failed { generation: 6, .. })
    });
    assert_eq!(get(&c, second, game), [98]);
    switch(7, third, 0);
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
    assert!(get(&c, first, game).is_empty());
    assert_eq!(get(&c, second, game), [98]);
    assert!(get(&c, third, game).is_empty());
}

#[test]
#[ignore = "requires a local Xvfb executable; Gamescope properties are simulated"]
fn gamescope_never_labels_shared_or_unverified_windows() {
    use wdeck_platform::{spawn_with_focus, FocusControl};
    for control in [FocusControl::Shared, FocusControl::SessionOwner] {
        let server = Server::start();
        let (c, root) = server.connect();
        let target = window(&c, root, b"target", true);
        set(&c, root, b"GAMESCOPE_FOCUSED_WINDOW", &[target]);
        focus(&c, target);
        if control == FocusControl::SessionOwner {
            set(&c, target, b"_NET_WM_PID", &[std::process::id() + 1]);
        }
        let platform = spawn_with_focus(Some(server.display.clone()), control).unwrap();
        platform
            .commands
            .send(Command::Focus {
                generation: 1,
                window: target,
                app_id: 0,
            })
            .unwrap();
        wait_event(&platform, |e| match control {
            FocusControl::Shared => matches!(e, Event::Focused { generation: 1, .. }),
            FocusControl::SessionOwner => matches!(e, Event::Failed { generation: 1, .. }),
        });
        assert!(get(&c, target, b"STEAM_GAME").is_empty());
        platform.commands.send(Command::Shutdown).unwrap();
        platform.thread.join().unwrap();
    }
}

#[test]
#[ignore = "requires a local Xvfb executable; Gamescope properties are simulated"]
fn gamescope_base_requests_can_only_be_reacquired_by_session_owner() {
    use wdeck_platform::{spawn_with_focus, FocusControl};
    for control in [FocusControl::Shared, FocusControl::SessionOwner] {
        let server = Server::start();
        let (connection, root) = server.connect();
        let home = window(&connection, root, b"home", true);
        let app = b"GAMESCOPECTRL_BASELAYER_APPID";
        let win = b"GAMESCOPECTRL_BASELAYER_WINDOW";
        set(&connection, root, b"GAMESCOPE_FOCUSED_WINDOW", &[home]);
        set(&connection, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[10]);
        focus(&connection, home);
        let platform = spawn_with_focus(Some(server.display.clone()), control).unwrap();
        let request = |generation| {
            platform
                .commands
                .send(Command::Focus {
                    generation,
                    window: home,
                    app_id: 10,
                })
                .unwrap()
        };
        request(1);
        wait_event(&platform, |e| {
            matches!(e, Event::Focused { generation: 1, .. })
        });
        // A launcher can publish its own ordered preference list and clear
        // the explicit XID while the home screen owns focus.
        set(&connection, root, app, &[42, 77]);
        set(&connection, root, win, &[0]);
        request(2);
        if control == FocusControl::SessionOwner {
            wait_event(&platform, |e| {
                matches!(e, Event::Focused { generation: 2, .. })
            });
            assert_eq!(get(&connection, root, app), [10]);
            assert_eq!(get(&connection, root, win), [home]);
        } else {
            wait_event(&platform, |e| {
                matches!(e, Event::Failed { generation: 2, .. })
            });
            assert_eq!(get(&connection, root, app), [42, 77]);
            assert_eq!(get(&connection, root, win), [0]);
        }
        set(&connection, home, b"STEAM_GAME", &[99]);
        request(3);
        wait_event(&platform, |e| {
            matches!(e, Event::Failed { generation: 3, .. })
        });
        platform.commands.send(Command::Shutdown).unwrap();
        platform.thread.join().unwrap();
        assert_eq!(get(&connection, root, app), [42, 77]);
        assert_eq!(get(&connection, root, win), [0]);
        assert_eq!(get(&connection, home, b"STEAM_GAME"), [99]);
    }
}

#[test]
#[ignore = "requires a local Xvfb executable; Gamescope properties are simulated"]
fn screenshot_rechecks_base_window_process_and_both_focus_properties() {
    let server = Server::start();
    let (c, root) = server.connect();
    let game = window(&c, root, b"game", true);
    let other = window(&c, root, b"other", true);
    set(&c, game, b"STEAM_GAME", &[10]);
    set(&c, root, b"GAMESCOPE_FOCUSED_WINDOW", &[game]);
    set(&c, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[10]);
    focus(&c, game);
    let platform = spawn(Some(server.display.clone())).unwrap();
    let Event::Windows(windows) = wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.len() == 2),
    ) else {
        unreachable!()
    };
    let info = windows.iter().find(|w| w.window == game).unwrap();
    let start = info.start_time.unwrap();
    let check = |pid, ticks| {
        wdeck_platform::screenshot_matches(Some(&server.display), game, 10, pid, ticks)
    };
    assert!(check(info.pid, start));
    assert!(!check(info.pid + 1, start));
    assert!(!check(info.pid, start + 1));
    focus(&c, other);
    assert!(!check(info.pid, start));
    focus(&c, game);
    set(&c, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[20]);
    assert!(!check(info.pid, start));
    set(&c, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[10]);
    set(&c, root, b"GAMESCOPE_FOCUSED_WINDOW", &[other]);
    assert!(!check(info.pid, start));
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

    set(&connection, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[20]);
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

    // Simulate Gamescope's focus properties only. XTest still exercises
    // the real X11 input shape, independently of the compositor's pointer.
    set(&connection, overlay, b"_WDECK_KEYBOARD_REGION", &[98, 200]);
    platform
        .commands
        .send(Command::Layer {
            generation: 5,
            window: overlay,
            base: second,
            app_id: 20,
            mode: LayerMode::Keyboard,
        })
        .unwrap();
    wait_event(&platform, |e| {
        *e == Event::Focused {
            generation: 5,
            window: second,
        }
    });
    assert_eq!(get(&connection, overlay, b"STEAM_INPUT_FOCUS"), [2]);
    assert_eq!(
        connection.get_input_focus().unwrap().reply().unwrap().focus,
        second
    );
    assert_eq!(pointer_click(&connection, root), second);

    // A stale passive request cannot reselect the previous app. Hiding the
    // helper leaves the compositor's current base control untouched as well.
    platform
        .commands
        .send(Command::Layer {
            generation: 6,
            window: overlay,
            base: first,
            app_id: 10,
            mode: LayerMode::Passthrough,
        })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Failed { generation: 6, .. })
    });
    assert_eq!(
        get(&connection, root, b"GAMESCOPECTRL_BASELAYER_WINDOW"),
        [second]
    );
    platform
        .commands
        .send(Command::Layer {
            generation: 7,
            window: overlay,
            base: first,
            app_id: 10,
            mode: LayerMode::Hidden,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while get(&connection, overlay, b"_NET_WM_WINDOW_OPACITY") != [0] {
        assert!(Instant::now() < deadline, "overlay was not hidden");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        get(&connection, root, b"GAMESCOPECTRL_BASELAYER_WINDOW"),
        [second]
    );
    assert_eq!(
        connection.get_input_focus().unwrap().reply().unwrap().focus,
        second
    );

    // Even a failed request to restore a vanished base must relinquish the overlay.
    connection.destroy_window(second).unwrap().check().unwrap();
    platform
        .commands
        .send(Command::Layer {
            generation: 8,
            window: overlay,
            base: second,
            app_id: 20,
            mode: LayerMode::Hidden,
        })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Failed { generation: 8, .. })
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
    focus_bursts(wdeck_platform::FocusControl::Shared, 24);
    focus_bursts(wdeck_platform::FocusControl::SessionOwner, 80);
}

fn focus_bursts(control: wdeck_platform::FocusControl, batch: usize) {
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
    let platform = wdeck_platform::spawn_with_focus(Some(server.display.clone()), control).unwrap();
    let expected_count = match control {
        wdeck_platform::FocusControl::Shared => 1,
        wdeck_platform::FocusControl::SessionOwner => visible.len(),
    };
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
    let mut verified_timings = Vec::new();
    for generation in 1..=100 {
        let (target, app_id) = if generation % 2 == 1 {
            (second, 20)
        } else {
            (first, 10)
        };
        for _ in 0..batch {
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
        for _ in 0..batch {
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
        platform
            .commands
            .send(Command::VerifyFocus { generation })
            .unwrap();
        wait_event(&platform, |event| {
            matches!(event, Event::FocusVerified { generation: confirmed, windows }
                if *confirmed == generation && windows.len() == expected_count && windows[0].window == target)
        });
        verified_timings.push(start.elapsed());
    }
    timings.sort_unstable();
    verified_timings.sort_unstable();
    eprintln!(
        "100 focus exchanges with {} inventory updates each: p50={:?} p95={:?} p99={:?}",
        batch * 2,
        timings[49],
        timings[94],
        timings[98]
    );
    eprintln!(
        "100 exchanges including final verification: p50={:?} p95={:?} p99={:?}",
        verified_timings[49], verified_timings[94], verified_timings[98]
    );
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

#[test]
#[ignore = "requires a local Xvfb executable; launches a private display"]
fn mapped_dialog_is_cataloged_before_external_focus_and_retires_old_confirmation() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let original = window(&connection, root, b"game", true);
    let frame = window(&connection, root, b"frame", true);
    let dialog = window(&connection, root, b"save dialog", false);
    connection
        .reparent_window(dialog, frame, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    set(&connection, dialog, b"WM_TRANSIENT_FOR", &[original]);
    set(&connection, root, b"_NET_CLIENT_LIST", &[original]);
    let platform = spawn(Some(server.display.clone())).unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.len() == 1),
    );
    platform
        .commands
        .send(Command::Focus {
            generation: 1,
            window: original,
            app_id: 0,
        })
        .unwrap();
    wait_event(&platform, |event| {
        *event
            == Event::Focused {
                generation: 1,
                window: original,
            }
    });

    // The client adds the dialog to the catalog and takes focus before the
    // output acknowledgment. Its frame is not part of the client catalog.
    let clients = atom(&connection, b"_NET_CLIENT_LIST");
    connection.grab_server().unwrap().check().unwrap();
    connection.map_window(dialog).unwrap().ignore_error();
    connection
        .change_property32(
            PropMode::REPLACE,
            root,
            clients,
            AtomEnum::WINDOW,
            &[original, dialog],
        )
        .unwrap()
        .ignore_error();
    connection
        .set_input_focus(InputFocus::PARENT, dialog, CURRENT_TIME)
        .unwrap()
        .ignore_error();
    connection.ungrab_server().unwrap().check().unwrap();
    platform
        .commands
        .send(Command::VerifyFocus { generation: 1 })
        .unwrap();
    let mut cataloged = false;
    let mut external = false;
    let mut rejected = false;
    wait_event(&platform, |event| {
        match event {
            Event::Windows(windows) => {
                cataloged |= windows.iter().any(|w| w.window == dialog && w.mapped)
            }
            Event::ExternalFocus {
                window: Some(window),
            } => {
                assert_eq!(*window, dialog);
                assert!(cataloged);
                external = true;
            }
            Event::Failed { generation: 1, .. } => rejected = true,
            Event::FocusVerified { generation: 1, .. } => panic!("old window was verified"),
            _ => (),
        }
        external && rejected
    });

    platform
        .commands
        .send(Command::Focus {
            generation: 2,
            window: dialog,
            app_id: 0,
        })
        .unwrap();
    wait_event(&platform, |event| {
        *event
            == Event::Focused {
                generation: 2,
                window: dialog,
            }
    });
    platform
        .commands
        .send(Command::VerifyFocus { generation: 2 })
        .unwrap();
    let fresh = wait_event(&platform, |event| {
        matches!(event, Event::FocusVerified { generation: 2, .. })
    });
    assert!(matches!(&fresh, Event::FocusVerified { windows, .. }
        if windows[0].window == dialog && windows[0].pid_verified && windows[0].mapped));

    platform
        .commands
        .send(Command::Close {
            window: dialog,
            lifetime: match &fresh {
                Event::FocusVerified { windows, .. } => windows[0].lifetime,
                _ => unreachable!(),
            },
            pid: std::process::id(),
            start_time: match fresh {
                Event::FocusVerified { windows, .. } => windows[0].start_time.unwrap(),
                _ => unreachable!(),
            },
        })
        .unwrap();
    let message = wait_x11(
        &connection,
        |event| matches!(event, XEvent::ClientMessage(m) if m.window == dialog),
    );
    assert!(
        matches!(message, XEvent::ClientMessage(m) if m.data.as_data32()[0] == atom(&connection, b"WM_DELETE_WINDOW"))
    );
    connection.destroy_window(dialog).unwrap().check().unwrap();
    set(&connection, root, b"_NET_CLIENT_LIST", &[original]);
    wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.len() == 1),
    );
    platform
        .commands
        .send(Command::VerifyFocus { generation: 2 })
        .unwrap();
    wait_event(&platform, |event| {
        assert!(!matches!(
            event,
            Event::FocusVerified { generation: 2, .. } | Event::Error(_)
        ));
        matches!(event, Event::Failed { generation: 2, .. })
    });
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

#[test]
#[ignore = "requires a local Xvfb executable; launches a private display"]
fn keyboard_region_routes_each_drag_once_and_releases_to_the_sidebar() {
    let server = Server::start();
    let (app, root) = server.connect();
    let (shell, _) = server.connect();
    let base = window(&app, root, b"app", true);
    let overlay = window(&shell, root, b"keyboard", false);
    let platform = spawn(Some(server.display.clone())).unwrap();
    wait_event(
        &platform,
        |e| matches!(e, Event::Windows(w) if w.len() == 2),
    );
    focus(&app, base);
    let layer = |generation, mode| {
        let window = if mode == LayerMode::Active {
            overlay
        } else {
            base
        };
        platform
            .commands
            .send(Command::Layer {
                generation,
                window: overlay,
                base,
                app_id: 100,
                mode,
            })
            .unwrap();
        wait_event(&platform, |e| *e == Event::Focused { generation, window });
        assert_eq!(
            app.get_input_focus().unwrap().reply().unwrap().focus,
            window
        );
    };
    let region = |start, end| {
        set(&shell, overlay, b"_WDECK_KEYBOARD_REGION", &[start, end]);
    };
    let wait_region = |start: i16, end: i16| {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let rects = shell
                .shape_get_rectangles(overlay, SK::INPUT)
                .unwrap()
                .reply()
                .unwrap()
                .rectangles;
            if matches!(&rects[..], [r] if r.y == start && r.height == (end-start) as u16 && r.width == 350)
            {
                return;
            }
            assert!(Instant::now() < until, "wrong region {rects:?}");
            thread::sleep(Duration::from_millis(2));
        }
    };
    let drag_at = |x: i16, y: i16, release_y: i16, owner: Window| {
        for (kind, detail, pos) in [(6, 0, y), (4, 1, y), (6, 0, release_y), (5, 1, release_y)] {
            app.xtest_fake_input(kind, detail, 0, root, x, 30 + pos, 0)
                .unwrap()
                .check()
                .unwrap();
        }
        for (client, id) in [(&app, base), (&shell, overlay)] {
            client.get_input_focus().unwrap().reply().unwrap();
            let mut buttons = Vec::new();
            while let Some(event) = client.poll_for_event().unwrap() {
                match event {
                    XEvent::ButtonPress(e) => buttons.push((e.event, true)),
                    XEvent::ButtonRelease(e) => buttons.push((e.event, false)),
                    _ => {}
                }
            }
            if id == owner {
                assert_eq!(buttons, [(owner, true), (owner, false)]);
            } else {
                assert!(buttons.is_empty(), "duplicate delivery {buttons:?}");
            }
        }
    };
    let drag = |y: i16, release_y: i16, owner: Window| drag_at(80, y, release_y, owner);
    let authorize = |ticket| {
        platform
            .commands
            .send(Command::BannerInput {
                window: overlay,
                ticket,
            })
            .unwrap();
    };
    let publish = |ticket, x| {
        set(
            &shell,
            overlay,
            b"_WDECK_BANNER_REGION",
            &[ticket, 0, x, 10, 345, 53],
        );
    };
    let wait_banner = |expected: Option<i16>| {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let rects = shell
                .shape_get_rectangles(overlay, SK::INPUT)
                .unwrap()
                .reply()
                .unwrap()
                .rectangles;
            if rects.iter().find(|r| r.y == 10).map(|r| r.x) == expected {
                return;
            }
            assert!(Instant::now() < until, "wrong banner region {rects:?}");
            thread::sleep(Duration::from_millis(2));
        }
    };
    region(98, 200);
    layer(1, LayerMode::Keyboard);
    wait_region(98, 200);
    drag(97, 97, base);
    drag(97, 180, base);
    drag(98, 5, overlay);
    region(0, 102);
    wait_region(0, 102);
    drag(101, 170, overlay);
    drag(102, 5, base);
    assert_eq!(app.get_input_focus().unwrap().reply().unwrap().focus, base);
    layer(2, LayerMode::Active);
    region(98, 200);
    wait_region(0, 200);
    drag(20, 190, overlay);
    layer(3, LayerMode::Keyboard);
    wait_region(98, 200);
    publish(8, 190);
    authorize(8);
    wait_banner(Some(190));
    drag_at(300, 20, 90, overlay);
    drag_at(300, 80, 20, base);
    drag(120, 20, overlay);
    drag(22, 22, base);
    region(0, 201);
    authorize(0);
    wait_region(98, 200);
    drag_at(300, 20, 20, base);
    drag(120, 20, overlay);
    region(102, 200);
    wait_region(102, 200);
    authorize(8);
    wait_banner(Some(190));
    layer(4, LayerMode::Passthrough);
    wait_banner(Some(190));
    publish(8, 265);
    wait_banner(Some(265));
    drag_at(230, 20, 20, base);
    drag_at(300, 20, 120, overlay);
    authorize(9);
    wait_banner(None);
    publish(9, 0);
    drag_at(300, 20, 20, base);
    publish(9, 190);
    wait_banner(Some(190));
    authorize(0);
    wait_banner(None);
    drag_at(300, 20, 20, base);
    assert_eq!(app.get_input_focus().unwrap().reply().unwrap().focus, base);
    region(0, 102);
    drag(10, 10, base);
    drag(170, 170, base);
    layer(5, LayerMode::Hidden);
    wait_region(0, 200);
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

#[test]
#[ignore = "requires a local Xvfb executable; launches a private display"]
fn override_redirect_menu_outside_client_list_is_observed_without_stealing_focus() {
    let server = Server::start();
    let (connection, root) = server.connect();
    let main = window(&connection, root, b"ordinary app", true);
    let menu = window(&connection, root, b"", false);
    connection
        .change_window_attributes(
            menu,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().override_redirect(1),
        )
        .unwrap()
        .check()
        .unwrap();
    connection
        .change_property32(
            PropMode::REPLACE,
            menu,
            atom(&connection, b"_NET_WM_WINDOW_TYPE"),
            AtomEnum::ATOM,
            &[atom(&connection, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")],
        )
        .unwrap()
        .check()
        .unwrap();
    set(&connection, root, b"_NET_CLIENT_LIST", &[main]);
    let platform = spawn(Some(server.display.clone())).unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Windows(w) if w.iter().any(|w| w.window == main)),
    );
    platform
        .commands
        .send(Command::Focus {
            generation: 1,
            window: main,
            app_id: 0,
        })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Focused { generation: 1, .. })
    });
    connection.map_window(menu).unwrap().check().unwrap();
    focus(&connection, menu);
    let mut cataloged = false;
    wait_event(&platform, |event| {
        if let Event::Windows(windows) = event {
            if let Some(w) = windows.iter().find(|w| w.window == menu && w.mapped) {
                assert!(w.override_redirect && w.ephemeral() && w.pid_verified);
                assert_eq!(w.transient_for, None);
                assert_eq!(w.kind, wdeck_platform::WindowKind::Menu);
                cataloged = true;
            }
        }
        if matches!(event, Event::ExternalFocus { window: Some(w) } if *w == menu) {
            assert!(cataloged);
            return true;
        }
        false
    });
    platform
        .commands
        .send(Command::VerifyFocus { generation: 1 })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Failed { generation: 1, .. })
    });
    assert_eq!(
        connection.get_input_focus().unwrap().reply().unwrap().focus,
        menu
    );
    // Missing EWMH type and missing parent still leave the override-redirect
    // menu ephemeral. A rescan is observational and must not reactivate main.
    connection
        .delete_property(menu, atom(&connection, b"_NET_WM_WINDOW_TYPE"))
        .unwrap()
        .check()
        .unwrap();
    platform.commands.send(Command::Scan).unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Windows(windows)
        if windows.iter().any(|w| w.window == menu && w.kind == wdeck_platform::WindowKind::Unknown && w.ephemeral()))
    });
    assert_eq!(
        connection.get_input_focus().unwrap().reply().unwrap().focus,
        menu
    );
    connection.destroy_window(menu).unwrap().check().unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::Windows(windows) if windows.iter().all(|w| w.window != menu)),
    );
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

#[test]
#[ignore = "requires a local Xvfb executable"]
fn managed_window_edges_follow_the_server_order_without_inventing_maps_on_rescan() {
    let server = Server::start();
    let (c, root) = server.connect();
    let home = window(&c, root, b"home", true);
    let first = window(&c, root, b"first", false);
    let last = window(&c, root, b"last", false);
    let platform = wdeck_platform::spawn_with_focus(
        Some(server.display.clone()),
        wdeck_platform::FocusControl::SessionOwner,
    )
    .unwrap();
    wait_event(&platform, |event| {
        assert!(!matches!(event, Event::WindowChanges { .. }));
        matches!(event, Event::Windows(w) if w.len() == 3)
    });
    platform
        .commands
        .send(Command::Focus {
            generation: 1,
            window: home,
            app_id: 0,
        })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Focused { generation: 1, .. })
    });
    c.grab_server().unwrap().check().unwrap();
    c.map_window(last).unwrap().ignore_error();
    c.map_window(first).unwrap().ignore_error();
    c.ungrab_server().unwrap().check().unwrap();
    let mut seen = Vec::new();
    wait_event(&platform, |event| {
        if let Event::WindowChanges {
            changes, windows, ..
        } = event
        {
            assert_eq!(changes.generation, 1);
            assert!(changes.mapped.iter().all(|xid| windows
                .iter()
                .any(|w| w.window == *xid && w.pid_verified && w.mapped)));
            seen.extend_from_slice(&changes.mapped);
        }
        seen.len() >= 2
    });
    assert_eq!(seen, [last, first]);
    platform.commands.send(Command::Scan).unwrap();
    wait_event(&platform, |event| {
        assert!(!matches!(event, Event::WindowChanges { .. }));
        matches!(event, Event::Windows(w) if w.len()==3)
    });
    c.unmap_window(first).unwrap().check().unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::WindowChanges { changes, .. } if changes.retired == [first] && changes.mapped.is_empty()),
    );
    c.map_window(first).unwrap().check().unwrap();
    wait_event(
        &platform,
        |event| matches!(event, Event::WindowChanges { changes, .. } if changes.mapped == [first]),
    );
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

#[test]
#[ignore = "requires a local Xvfb executable; Gamescope properties are simulated"]
fn pinned_base_reports_client_activation_even_when_keyboard_focus_returns() {
    use x11rb::protocol::xproto::ClientMessageEvent;

    let server = Server::start();
    let (c, root) = server.connect();
    let base = window(&c, root, b"parent", true);
    let child = window(&c, root, b"auxiliary", false);
    let replacement = window(&c, root, b"auxiliary", false);
    for w in [base, child, replacement] {
        set(&c, w, b"STEAM_GAME", &[42]);
        c.change_property32(
            PropMode::REPLACE,
            w,
            atom(&c, b"_NET_WM_WINDOW_TYPE"),
            AtomEnum::ATOM,
            &[atom(&c, b"_NET_WM_WINDOW_TYPE_NORMAL")],
        )
        .unwrap()
        .check()
        .unwrap();
    }
    set(&c, root, b"GAMESCOPE_FOCUSED_WINDOW", &[base]);
    set(&c, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[42]);
    focus(&c, base);
    let platform = wdeck_platform::spawn_with_focus(
        Some(server.display.clone()),
        wdeck_platform::FocusControl::SessionOwner,
    )
    .unwrap();
    platform
        .commands
        .send(Command::Focus {
            generation: 1,
            window: base,
            app_id: 42,
        })
        .unwrap();
    wait_event(&platform, |event| {
        matches!(event, Event::Focused { generation: 1, .. })
    });

    let active = atom(&c, b"_NET_ACTIVE_WINDOW");
    let padding = atom(&c, b"_WDECK_X11_BATCH_FIXTURE");
    let fill = |count| {
        for index in 0..count {
            c.change_property32(
                PropMode::REPLACE,
                root,
                padding,
                AtomEnum::CARDINAL,
                &[index],
            )
            .unwrap()
            .ignore_error();
        }
    };
    let request = |window, source| {
        let message = ClientMessageEvent::new(32, window, active, [source, CURRENT_TIME, 0, 0, 0]);
        c.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
            message,
        )
        .unwrap()
        .ignore_error();
    };
    for (round, child) in [child, child, replacement].into_iter().enumerate() {
        // The pinned compositor can return focus to the parent in the same
        // X batch. A remapped window must receive its own fresh request.
        c.grab_server().unwrap().check().unwrap();
        c.map_window(child).unwrap().ignore_error();
        // The map yields a root and a window event. A valid request at
        // the end of the usual 64-event batch must still be delivered.
        if round == 0 {
            fill(62);
        }
        request(child, 1);
        c.set_input_focus(InputFocus::PARENT, child, CURRENT_TIME)
            .unwrap()
            .ignore_error();
        c.set_input_focus(InputFocus::PARENT, base, CURRENT_TIME)
            .unwrap()
            .ignore_error();
        c.ungrab_server().unwrap().check().unwrap();
        wait_event(&platform, |event| match event {
            Event::ActivationRequested { request, windows }
            | Event::WindowChanges {
                request: Some(request),
                windows,
                ..
            } => {
                assert_eq!(request.generation, 1);
                assert_eq!(request.window, child);
                assert!(windows
                    .iter()
                    .any(|w| w.window == child && w.mapped && w.pid_verified));
                true
            }
            Event::ExternalFocus { .. } => panic!("a request is not actual keyboard focus"),
            _ => false,
        });
        // X11 cannot commit a focus change without the session's handoff.
        assert_eq!(get(&c, root, b"GAMESCOPECTRL_BASELAYER_WINDOW"), [base]);
        // A request cannot follow a later unmap/remap or reparent, including
        // when the final inventory would show the same XID and process.
        c.grab_server().unwrap().check().unwrap();
        // Put the activation at the original limit. The lifetime change
        // following it must cancel the old intent even if the XID survives.
        fill(63);
        request(child, 1);
        if round == 0 {
            c.unmap_window(child).unwrap().ignore_error();
            c.map_window(child).unwrap().ignore_error();
        } else {
            c.reparent_window(child, base, 0, 0).unwrap().ignore_error();
            c.reparent_window(child, root, 0, 0).unwrap().ignore_error();
        }
        c.ungrab_server().unwrap().check().unwrap();
        platform
            .commands
            .send(Command::VerifyFocus { generation: 1 })
            .unwrap();
        wait_event(&platform, |event| {
            assert!(!matches!(
                event,
                Event::ActivationRequested { .. }
                    | Event::WindowChanges {
                        request: Some(_),
                        ..
                    }
            ));
            matches!(event, Event::FocusVerified { generation: 1, .. })
        });
        request(base, 1);
        request(child, 2);
        c.unmap_window(child).unwrap().check().unwrap();
        wait_event(&platform, |event| {
            assert!(!matches!(
                event,
                Event::ActivationRequested { .. }
                    | Event::WindowChanges {
                        request: Some(_),
                        ..
                    }
            ));
            matches!(event, Event::WindowChanges{changes,windows,..} if changes.retired.contains(&child) && windows.iter().any(|w| w.window == child && !w.mapped))
        });
        if round == 1 {
            c.grab_server().unwrap().check().unwrap();
            request(child, 1);
            c.destroy_window(child).unwrap().check().unwrap();
            c.ungrab_server().unwrap().check().unwrap();
            wait_event(&platform, |event| {
                assert!(!matches!(
                    event,
                    Event::ActivationRequested { .. }
                        | Event::WindowChanges {
                            request: Some(_),
                            ..
                        }
                ));
                matches!(event, Event::WindowChanges{changes,windows,..} if changes.retired.contains(&child) && windows.iter().all(|w| w.window != child))
            });
        }
    }
    // The auxiliary window is already mapped on a retry. Exercise a followed
    // menu as well as one whose keyboard focus suspended the session lease.
    let menu = native_menu(&c, root);
    set(&c, menu, b"STEAM_GAME", &[42]);
    c.map_window(replacement).unwrap().check().unwrap();
    let nested = window(&c, base, b"nested", true);
    let leaf = window(&c, nested, b"leaf", true);
    for generation in 2..=4 {
        let send = |command| platform.commands.send(command).unwrap();
        send(Command::Focus {
            generation,
            window: base,
            app_id: 42,
        });
        wait_event(
            &platform,
            |event| matches!(event, Event::Focused { generation: g, .. } if *g == generation),
        );
        let follow = generation != 2;
        if follow {
            send(Command::FollowMenus { generation });
            send(Command::VerifyFocus { generation });
            wait_event(
                &platform,
                |event| matches!(event, Event::FocusVerified { generation: g, .. } if *g == generation),
            );
        }
        c.map_window(menu).unwrap().check().unwrap();
        focus(&c, menu);
        if follow {
            send(Command::VerifyFocus { generation });
            wait_event(
                &platform,
                |event| matches!(event, Event::FocusVerified { generation: g, .. } if *g == generation),
            );
        } else {
            wait_event(
                &platform,
                |event| matches!(event, Event::ExternalFocus { window: Some(w) } if *w == menu),
            );
        }
        c.grab_server().unwrap().check().unwrap();
        request(base, 1);
        request(replacement, 1);
        if generation != 4 {
            c.set_input_focus(InputFocus::PARENT, root, CURRENT_TIME)
                .unwrap()
                .ignore_error();
        }
        if generation == 3 {
            c.unmap_window(menu).unwrap().ignore_error();
            c.set_input_focus(InputFocus::PARENT, leaf, CURRENT_TIME)
                .unwrap()
                .ignore_error();
        }
        c.ungrab_server().unwrap().check().unwrap();
        wait_event(&platform, |event| match event {
            Event::ActivationRequested { request, windows }
            | Event::WindowChanges {
                request: Some(request),
                windows,
                ..
            } => {
                assert_eq!(
                    request,
                    &wdeck_platform::Activation {
                        generation,
                        base,
                        app_id: 42,
                        window: replacement
                    }
                );
                assert!(windows.iter().any(|w| w.window == replacement && w.mapped));
                true
            }
            Event::ExternalFocus { .. } => panic!("menu fallback preceded its activation"),
            _ => false,
        });
        if generation == 4 {
            focus(&c, root);
        }
        if generation != 3 {
            wait_event(&platform, |event| {
                matches!(event, Event::ExternalFocus { window: None })
            });
            send(Command::VerifyFocus { generation });
            wait_event(&platform, |event| {
                assert!(!matches!(event, Event::FocusVerified { .. }));
                matches!(event, Event::Failed { generation: g, .. } if *g == generation)
            });
            c.unmap_window(menu).unwrap().check().unwrap();
            focus(&c, leaf);
            wait_event(
                &platform,
                |event| matches!(event, Event::ExternalFocus { window: Some(w) } if *w == base),
            );
        }
    }
    platform.commands.send(Command::Shutdown).unwrap();
    platform.thread.join().unwrap();
}

fn native_menu(c: &RustConnection, root: Window) -> Window {
    let menu = window(c, root, b"menu", false);
    c.change_window_attributes(
        menu,
        &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().override_redirect(1),
    )
    .unwrap()
    .check()
    .unwrap();
    c.change_property32(
        PropMode::REPLACE,
        menu,
        atom(c, b"_NET_WM_WINDOW_TYPE"),
        AtomEnum::ATOM,
        &[atom(c, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")],
    )
    .unwrap()
    .check()
    .unwrap();
    menu
}

#[test]
#[ignore = "requires a local Xvfb executable; Gamescope properties are simulated"]
fn keyboard_mouse_menu_keeps_base_until_ownership_changes() {
    let server = Server::start();
    let (c, root) = server.connect();
    let base = window(&c, root, b"base", true);
    let menu = native_menu(&c, root);
    for w in [menu, base] {
        set(&c, w, b"STEAM_GAME", &[42]);
    }
    set(&c, root, b"GAMESCOPE_FOCUSED_WINDOW", &[base]);
    set(&c, root, b"GAMESCOPE_FOCUSED_APP_GFX", &[42]);
    focus(&c, base);
    let platform = spawn(Some(server.display.clone())).unwrap();
    let send = |command| platform.commands.send(command).unwrap();
    send(Command::Focus {
        generation: 1,
        window: base,
        app_id: 42,
    });
    wait_event(&platform, |event| {
        matches!(event, Event::Focused { generation: 1, .. })
    });
    send(Command::FollowMenus { generation: 1 });
    send(Command::VerifyFocus { generation: 1 });
    wait_event(&platform, |e| {
        matches!(e, Event::FocusVerified { generation: 1, .. })
    });
    c.map_window(menu).unwrap().check().unwrap();
    focus(&c, menu);
    send(Command::VerifyFocus { generation: 1 });
    wait_event(&platform, |e| {
        assert!(!matches!(
            e,
            Event::ExternalFocus { .. } | Event::Failed { .. }
        ));
        matches!(e, Event::FocusVerified { generation: 1, .. })
    });
    assert_eq!(c.get_input_focus().unwrap().reply().unwrap().focus, menu);
    set(&c, menu, b"STEAM_GAME", &[99]);
    wait_event(
        &platform,
        |e| matches!(e,Event::ExternalFocus{window:Some(w)} if *w==menu),
    );
    send(Command::Shutdown);
    platform.thread.join().unwrap();
}
