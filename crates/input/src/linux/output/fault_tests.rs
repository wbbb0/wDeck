use super::*;
use x11rb::{
    protocol::xproto::{CreateWindowAux, InputFocus, WindowClass},
    COPY_DEPTH_FROM_PARENT, CURRENT_TIME,
};

fn focused(display: &str) -> (RustConnection, u32) {
    let (c, screen) = x11rb::connect(Some(display)).unwrap();
    let root = c.setup().roots[screen].root;
    let window = c.generate_id().unwrap();
    c.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        600,
        500,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::default(),
    )
    .unwrap()
    .check()
    .unwrap();
    c.map_window(window).unwrap().check().unwrap();
    c.set_input_focus(InputFocus::PARENT, window, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    c.warp_pointer(0u32, window, 0, 0, 0, 0, 60, 60)
        .unwrap()
        .check()
        .unwrap();
    (c, window)
}

#[test]
#[ignore = "private Xvfb"]
fn stalled_focus_is_bounded_and_a_late_reply_cannot_authorize_input() {
    let (_server, display) = crate::tests::x11::start();
    let (c, window) = focused(&display);
    let mut output = Output::new(Some(display));
    output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    c.grab_server().unwrap().check().unwrap();
    let other = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        c.ungrab_server().unwrap().check().unwrap();
        c
    });
    let start = Instant::now();
    let result = output.verify_focus();
    let elapsed = start.elapsed();
    let _c = other.join().unwrap();
    eprintln!("focus wait {elapsed:?}: {result:?}");
    assert!(elapsed < Duration::from_millis(350));
    assert!(matches!(result, Err(OutputLoss::Backend(_))));
    assert!(output.verify_focus().is_err());
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum At {
    Grabbed,
    Press,
    ConfirmedPress,
    BeforeUngrab,
    BeforeFlush,
    Release,
    Fence,
    RescueUngrab,
}
thread_local! { static PAUSE:Cell<Option<At>>=const { Cell::new(None) }; }
thread_local! { static REVOKE_ON_RELEASE:Cell<Option<std::path::PathBuf>>=const { Cell::new(None) }; }

pub(super) fn pause(c: &RustConnection, at: At) {
    if at == At::Release {
        if let Some(path) = REVOKE_ON_RELEASE.take() {
            c.flush().unwrap();
            std::fs::remove_file(path).unwrap();
        }
    }
    if PAUSE.get() == Some(at) {
        PAUSE.set(None);
        c.flush().unwrap();
        // Wait for the real deadline to shut down the private stream while
        // this thread is inside x11rb. Never alter the independent observer.
        while c.wait_for_event().is_ok() {}
    }
}

const CHORD: [OutputButton; 3] = [
    OutputButton::Key(Key::Control),
    OutputButton::Key(Key::A),
    OutputButton::Mouse(MouseButton::Left),
];
fn press(output: &mut Output) {
    for button in CHORD {
        output.write(OutputEvent::Button(button, true)).unwrap();
    }
    output.flush().unwrap();
}

fn check_levels(observer: RustConnection, codes: [u8; 2], down: bool) -> RustConnection {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let map = observer.query_keymap().unwrap().reply().unwrap().keys;
        for code in codes {
            assert_eq!(map[usize::from(code / 8)] & (1 << (code % 8)) != 0, down);
        }
        let root = observer.setup().roots[0].root;
        assert_eq!(
            observer
                .query_pointer(root)
                .unwrap()
                .reply()
                .unwrap()
                .mask
                .contains(xproto::KeyButMask::BUTTON1),
            down
        );
        tx.send(observer).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(1))
        .expect("server grab or input levels not restored")
}

#[test]
#[ignore = "private Xvfb"]
fn interrupted_grab_chord_drag_release_and_flush_are_fenced() {
    let (_server, display) = crate::tests::x11::start();
    let (mut c, window) = focused(&display);
    let mut output = Output::new(Some(display));
    for at in [
        At::Grabbed,
        At::ConfirmedPress,
        At::BeforeUngrab,
        At::BeforeFlush,
        At::Release,
        At::Fence,
    ] {
        output.begin_batch();
        output
            .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
            .unwrap();
        let x = output.x11.as_ref().unwrap();
        let codes = [x.keys[&Key::Control], x.keys[&Key::A]];
        if at != At::ConfirmedPress {
            press(&mut output);
            c = check_levels(c, codes, true);
        }
        output.begin_batch();
        let start = Instant::now();
        PAUSE.set(Some(at));
        if at != At::Fence {
            let event = match at {
                At::ConfirmedPress => OutputEvent::Button(CHORD[0], true),
                At::Release => OutputEvent::Button(CHORD[2], false),
                _ => OutputEvent::Move(1, 0),
            };
            output.write(event).unwrap();
            assert!(matches!(output.flush(), Err(OutputLoss::Backend(_))));
        }
        assert_eq!(output.fence(), Ok(()), "{at:?}");
        assert_eq!(PAUSE.get(), None);
        eprintln!(
            "interrupted {at:?} and neutralized in {:?}",
            start.elapsed()
        );
        assert!(start.elapsed() < Duration::from_millis(400));
        c = check_levels(c, codes, false);
        assert!(output.pending.is_empty() && output.unresolved.is_none());
    }
}

#[test]
#[ignore = "private Xvfb"]
fn unavailable_server_never_reports_clean_or_replays_across_generations() {
    let (_server, display) = crate::tests::x11::start();
    let (c, window) = focused(&display);
    let mut output = Output::new(Some(display));
    let prepare =
        |out: &mut Output| out.prepare(Target::Game { window }, OutputMode::KeyboardMouse);
    prepare(&mut output).unwrap();
    press(&mut output);
    c.grab_server().unwrap().check().unwrap();
    output.begin_batch();
    let start = Instant::now();
    assert!(output.fence().is_err());
    assert!(start.elapsed() < Duration::from_millis(400));
    c.ungrab_server().unwrap().check().unwrap();
    assert!(output.fence().is_err());
    assert!(output
        .unresolved
        .as_ref()
        .is_some_and(|held| !held.is_empty()));
    output.begin_batch();
    assert!(prepare(&mut output).is_err());
    assert!(output.write(OutputEvent::Button(CHORD[0], true)).is_err());
}

#[test]
#[ignore = "private Xvfb"]
fn a_revoked_seat_never_sends_a_global_release_to_the_next_owner() {
    let (_server, display) = crate::tests::x11::start();
    let (c, window) = focused(&display);
    let mut output = Output::new(Some(display));
    output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    press(&mut output);
    let x = output.x11.as_ref().unwrap();
    let codes = [x.keys[&Key::Control], x.keys[&Key::A]];
    assert!(output.retire(|| false).is_err());
    assert!(output.retire(|| true).is_err());
    let _c = check_levels(c, codes, true);
}

#[test]
#[ignore = "private Xvfb"]
fn setup_reconnect_watch_and_successive_batches_use_one_deadline() {
    let (_server, display) = crate::tests::x11::start();
    let (c, window) = focused(&display);
    let mut output = Output::new(Some(display));
    let prepare = |out: &mut Output| out.prepare(Target::Game { window }, OutputMode::MappedXbox);
    c.grab_server().unwrap().check().unwrap();
    let start = Instant::now();
    output.begin_batch();
    assert!(prepare(&mut output).is_err());
    assert!(start.elapsed() < Duration::from_millis(350));
    assert!(prepare(&mut output).is_err());
    assert!(start.elapsed() < Duration::from_millis(350));
    c.ungrab_server().unwrap().check().unwrap();
    output.begin_batch();
    prepare(&mut output).unwrap();
    output.watch_native().unwrap();
    c.grab_server().unwrap().check().unwrap();
    let start = Instant::now();
    let other = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(90));
        c.ungrab_server().unwrap().check().unwrap();
        c
    });
    output.begin_batch();
    output.verify_focus().unwrap();
    let c = other.join().unwrap();
    c.grab_server().unwrap().check().unwrap();
    assert!(output.stop_native_watch().is_err());
    assert!(start.elapsed() < IO_BUDGET + Duration::from_millis(55));
    c.ungrab_server().unwrap().check().unwrap();
    output.fence().unwrap();
    for _ in 0..10 {
        output.begin_batch();
        prepare(&mut output).unwrap();
        output.watch_native().unwrap();
        output.stop_native_watch().unwrap();
        output.fence().unwrap();
    }
    output.begin_batch();
    prepare(&mut output).unwrap();
    std::thread::sleep(IO_BUDGET + Duration::from_millis(30));
    output.begin_batch();
    output.verify_focus().unwrap();
}

#[test]
#[ignore = "private Xvfb"]
fn emergency_cleanup_does_not_take_over_preexisting_input() {
    let (_server, display) = crate::tests::x11::start();
    let (c, window) = focused(&display);
    let mut output = Output::new(Some(display));
    output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    let x = output.x11.as_ref().unwrap();
    let codes = [x.keys[&Key::Control], x.keys[&Key::A]];
    for code in codes {
        c.xtest_fake_input(xproto::KEY_PRESS_EVENT, code, 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }
    c.xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 1, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    press(&mut output);
    assert!(output.x11.as_ref().unwrap().held.is_empty());
    output.write(OutputEvent::Scroll(2, 1)).unwrap();
    for pressed in [true, false] {
        output
            .write(OutputEvent::Button(
                OutputButton::Mouse(MouseButton::Back),
                pressed,
            ))
            .unwrap();
    }
    output.flush().unwrap();
    output.fence().unwrap();
    let _c = check_levels(c, codes, true);
}

#[test]
#[ignore = "private Xvfb"]
fn a_stalled_worker_shutdown_reports_unconfirmed_releases() {
    let (_server, display) = crate::tests::x11::start();
    let (c, window) = focused(&display);
    let mut backend = crate::linux::LinuxBackend::new(InputOptions {
        display: Some(display),
        devices: vec![],
        system_keys: Default::default(),
    })
    .unwrap();
    backend
        .output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    press(&mut backend.output);
    let worker = crate::worker::start(backend).unwrap();
    c.grab_server().unwrap().check().unwrap();
    let start = Instant::now();
    worker.send(InputCommand::Shutdown).unwrap();
    while !worker.thread.is_finished() {
        assert!(start.elapsed() < Duration::from_millis(600));
        std::thread::sleep(Duration::from_millis(2));
    }
    worker.thread.join().unwrap();
    c.ungrab_server().unwrap().check().unwrap();
    assert!(worker.events.try_iter().any(|e| matches!(
        e,
        InputEvent::OutputLost {
            reason: OutputLoss::Backend(_),
            ..
        }
    )));
}

#[test]
#[ignore = "private Xvfb"]
fn failed_fence_blocks_stopped_and_focus_ready_even_on_a_new_generation() {
    let (_server, display) = crate::tests::x11::start();
    let (_c, window) = focused(&display);
    let mut backend = crate::linux::LinuxBackend::new(InputOptions {
        display: Some(display),
        devices: vec![],
        system_keys: Default::default(),
    })
    .unwrap();
    backend
        .output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    press(&mut backend.output);
    assert!(backend.output.retire(|| false).is_err());
    let worker = crate::worker::start(backend).unwrap();
    for generation in [1, 2] {
        worker
            .send(InputCommand::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        worker
            .send(InputCommand::ConfirmFocus {
                generation,
                seat_sequence: None,
                target: Target::Ui { window: 0 },
                preset: Preset::desktop(),
                keyboard_capture: None,
            })
            .unwrap();
        assert!(
            matches!(worker.events.recv_timeout(Duration::from_secs(2)).unwrap(),
            InputEvent::OutputLost{generation:g,reason:OutputLoss::Backend(_)} if g==generation)
        );
    }
    worker.send(InputCommand::Shutdown).unwrap();
    worker.thread.join().unwrap();
    assert!(!worker.events.try_iter().any(|e| matches!(
        e,
        InputEvent::Stopped { .. } | InputEvent::FocusReady { .. }
    )));
}

#[test]
#[ignore = "private Xvfb"]
fn recovery_uses_only_the_original_server_and_never_replays_a_pending_press() {
    let (_old, display) = crate::tests::x11::start();
    let (original, old_window) = focused(&display);
    let (_new, replacement) = crate::tests::x11::start();
    let (other, new_window) = focused(&replacement);
    let mut out = Output::new(Some(display));
    out.prepare(
        Target::Game { window: old_window },
        OutputMode::KeyboardMouse,
    )
    .unwrap();
    press(&mut out);
    let old = out.x11.as_ref().unwrap();
    let codes = [old.keys[&Key::Control], old.keys[&Key::A]];
    for code in codes {
        other
            .xtest_fake_input(xproto::KEY_PRESS_EVENT, code, 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }
    other
        .xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 1, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    out.display = Some(replacement);
    out.begin_batch();
    out.write(OutputEvent::Button(OutputButton::Key(Key::B), true))
        .unwrap();
    PAUSE.set(Some(At::Grabbed));
    assert!(out.flush().is_err());
    out.fence().unwrap();
    let _original = check_levels(original, codes, false);
    let other = check_levels(other, codes, true);
    out.begin_batch();
    out.prepare(
        Target::Game { window: new_window },
        OutputMode::KeyboardMouse,
    )
    .unwrap();
    out.flush().unwrap();
    let b = out.x11.as_ref().unwrap().keys[&Key::B];
    assert!(!recovery::down(&other, new_window, xproto::KEY_PRESS_EVENT, b).unwrap());
}

#[test]
#[ignore = "private Xvfb"]
fn lost_release_reply_does_not_authorize_releasing_a_new_press() {
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    for button in [CHORD[0], CHORD[2]] {
        let mut output = Output::new(Some(display.clone()));
        output
            .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
            .unwrap();
        let x = output.x11.as_ref().unwrap();
        let (kind, code) = match button {
            OutputButton::Key(key) => (xproto::KEY_PRESS_EVENT, x.keys[&key]),
            OutputButton::Mouse(mouse) => (xproto::BUTTON_PRESS_EVENT, mouse_code(mouse)),
            _ => unreachable!(),
        };
        let other_code = x.keys[&Key::A];
        output.write(OutputEvent::Button(CHORD[1], true)).unwrap();
        output.write(OutputEvent::Button(button, true)).unwrap();
        output.flush().unwrap();
        output.begin_batch();
        PAUSE.set(Some(At::Release));
        output.write(OutputEvent::Button(button, false)).unwrap();
        assert!(output.flush().is_err());
        assert!(!recovery::down(&other, window, kind, code).unwrap());
        other
            .xtest_fake_input(kind, code, 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
        let result = output.fence();
        assert!(
            recovery::down(&other, window, kind, code).unwrap(),
            "foreign press released"
        );
        assert!(result.is_err());
        assert!(output.ready().is_err());
        assert!(!recovery::down(&other, window, xproto::KEY_PRESS_EVENT, other_code).unwrap());
        assert_eq!(output.unresolved, Some(BTreeSet::from([(kind, code)])));
        other
            .xtest_fake_input(kind + 1, code, 0, 0, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }
}

#[test]
#[ignore = "private Xvfb"]
fn failed_rescue_barrier_stays_closed_even_after_levels_settle() {
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let mut output = Output::new(Some(display));
    output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    press(&mut output);
    let x = output.x11.as_ref().unwrap();
    let codes = [x.keys[&Key::Control], x.keys[&Key::A]];
    output.begin_batch();
    PAUSE.set(Some(At::BeforeUngrab));
    output.write(OutputEvent::Move(1, 0)).unwrap();
    assert!(output.flush().is_err());
    PAUSE.set(Some(At::RescueUngrab));
    assert!(output.fence().is_err());
    assert_eq!(PAUSE.get(), None);
    let _other = check_levels(other, codes, false);
    output.begin_batch();
    assert!(output.fence().is_err());
    assert!(output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .is_err());
}

fn with_seat(display: String, window: u32) -> (tempfile::TempDir, crate::linux::LinuxBackend) {
    use crate::{linux::seat, worker::Backend};
    let (root, seat) = seat::tests::active_fixture().unwrap();
    let mut backend = crate::linux::LinuxBackend::new(InputOptions {
        display: Some(display),
        devices: vec![],
        system_keys: Default::default(),
    })
    .unwrap();
    backend.seat = Some(seat);
    backend
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    (root, backend)
}

#[test]
#[ignore = "private Xvfb"]
fn heartbeat_cannot_revoke_an_authorized_fence() {
    use crate::worker::Backend;
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let (root, mut backend) = with_seat(display, window);
    press(&mut backend.output);
    let x = backend.output.x11.as_ref().unwrap();
    let codes = [x.keys[&Key::Control], x.keys[&Key::A]];
    std::fs::write(root.path().join("heartbeat.part"), "1 2\n").unwrap();
    std::fs::rename(
        root.path().join("heartbeat.part"),
        root.path().join("heartbeat"),
    )
    .unwrap();
    backend.fence().unwrap();
    let _other = check_levels(other, codes, false);
    assert!(!backend.seat_revoked(Instant::now()));
    assert!(backend.seat_authorized());
}

#[test]
#[ignore = "private Xvfb"]
fn revocation_during_grab_wait_prevents_injection() {
    use crate::worker::Backend;
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let (root, mut backend) = with_seat(display, window);
    press(&mut backend.output);
    for button in CHORD {
        backend.output(OutputEvent::Button(button, false)).unwrap();
    }
    backend.flush().unwrap();
    let x = backend.output.x11.as_ref().unwrap();
    let codes = [x.keys[&Key::Control], x.keys[&Key::A]];
    other.grab_server().unwrap().check().unwrap();
    let path = root.path().join("controller-seat");
    let other = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        std::fs::remove_file(path).unwrap();
        other.ungrab_server().unwrap().check().unwrap();
        other
    });
    backend.begin_output_batch();
    for button in CHORD {
        backend.output(OutputEvent::Button(button, true)).unwrap();
    }
    let result = backend.flush();
    let _other = check_levels(other.join().unwrap(), codes, false);
    assert!(result.is_err());
    assert!(backend.seat_revoked(Instant::now()));
    assert!(!backend.seat_authorized());
}

#[test]
#[ignore = "private Xvfb"]
fn shutdown_preempts_queued_reconnects() {
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let backend = crate::linux::LinuxBackend::new(InputOptions {
        display: Some(display),
        devices: vec![],
        system_keys: Default::default(),
    })
    .unwrap();
    other.grab_server().unwrap().check().unwrap();
    let worker = crate::worker::start(backend).unwrap();
    for generation in 1..=8 {
        worker
            .send(InputCommand::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        worker
            .send(InputCommand::ConfirmFocus {
                generation,
                seat_sequence: None,
                target: Target::Game { window },
                preset: Preset::desktop(),
                keyboard_capture: None,
            })
            .unwrap();
    }
    let start = Instant::now();
    worker.send(InputCommand::Shutdown).unwrap();
    while !worker.thread.is_finished() {
        assert!(
            start.elapsed() < Duration::from_millis(600),
            "shutdown blocked by queued reconnects"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    other.ungrab_server().unwrap().check().unwrap();
    worker.thread.join().unwrap();
}

#[test]
#[ignore = "private Xvfb"]
fn broken_stream_before_first_press_cannot_claim_another_clients_code() {
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let mut output = Output::new(Some(display));
    output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    output.write(OutputEvent::Button(CHORD[1], true)).unwrap();
    output.flush().unwrap();
    output.begin_batch();
    let x = output.x11.as_mut().unwrap();
    let kind = xproto::KEY_PRESS_EVENT;
    let (code, ours) = (x.keys[&Key::Control], x.keys[&Key::A]);
    deadline::interrupt(&x.socket);
    assert!(x.button(kind, code, true, &mut || true).is_err());
    assert!(!recovery::down(&other, window, kind, code).unwrap());
    other
        .xtest_fake_input(kind, code, 0, 0, 0, 0, 0)
        .unwrap()
        .check()
        .unwrap();
    let result = output.fence();
    assert!(
        recovery::down(&other, window, kind, code).unwrap(),
        "foreign press released"
    );
    assert!(!recovery::down(&other, window, kind, ours).unwrap());
    assert!(result.is_err());
    assert_eq!(output.unresolved, Some(BTreeSet::from([(kind, code)])));
}

#[test]
#[ignore = "private Xvfb"]
fn flushed_first_press_without_confirmation_fails_closed() {
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let mut output = Output::new(Some(display));
    output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .unwrap();
    let code = output.x11.as_ref().unwrap().keys[&Key::Control];
    let kind = xproto::KEY_PRESS_EVENT;
    output.begin_batch();
    let start = Instant::now();
    PAUSE.set(Some(At::Press));
    output.write(OutputEvent::Button(CHORD[0], true)).unwrap();
    assert!(matches!(output.flush(), Err(OutputLoss::Backend(_))));
    assert_eq!(PAUSE.get(), None);
    assert_eq!(output.fence(), Err(UNRELEASED.into()));
    assert!(start.elapsed() < Duration::from_millis(400));
    assert_eq!(output.unresolved, Some(BTreeSet::from([(kind, code)])));
    assert!(recovery::down(&other, window, kind, code).unwrap());
    output.begin_batch();
    assert!(output
        .prepare(Target::Game { window }, OutputMode::KeyboardMouse)
        .is_err());
}

#[test]
#[ignore = "private Xvfb"]
fn last_xtest_reply_cannot_authorize_mapped_delivery_after_revoke() {
    use crate::worker::Backend;
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let (root, mut backend) = with_seat(display, window);
    let code = backend.output.x11.as_ref().unwrap().keys[&Key::Control];
    backend.output(OutputEvent::Button(CHORD[0], true)).unwrap();
    backend.flush().unwrap();
    REVOKE_ON_RELEASE.set(Some(root.path().join("controller-seat")));
    backend
        .output(OutputEvent::Button(CHORD[0], false))
        .unwrap();
    let result = backend.flush();
    assert!(REVOKE_ON_RELEASE.take().is_none());
    assert!(!recovery::down(&other, window, xproto::KEY_PRESS_EVENT, code).unwrap());
    assert_eq!(result, Err(OutputLoss::SeatUnavailable));
    assert!(backend.seat_revoked(Instant::now()));
    backend.fence().unwrap();
}

#[test]
#[ignore = "private Xvfb"]
fn seat_revoked_while_verifying_focus_cancels_delivery() {
    use crate::{tests::gestures::*, worker::Backend};
    let (_server, display) = crate::tests::x11::start();
    let (other, window) = focused(&display);
    let (root, mut backend) = with_seat(display, window);
    let now = Instant::now();
    let mut engine = handheld(now, Target::Game { window }, Preset::desktop());
    engine.keys = SystemKeys::PocketDs;
    quick(&mut engine, true, 0, now, now);
    timed(&mut engine, 2, Button::Extra, true, now);
    quick(&mut engine, false, 1000, now, now);
    let routed = |phase| InputEvent::Routed {
        generation: 1,
        owner: InputOwner {
            layer: InputLayer::Foreground,
            instance: 1,
        },
        action: RoutedAction::Navigation(Navigation::Confirm),
        phase,
        pressed_at: None,
    };
    engine.event(InputEvent::System {
        generation: 1,
        action: SystemAction::Mute,
    });
    engine.event(routed(InputPhase::Release));
    engine.event(InputEvent::BottomIdle);
    let (tx, rx) = std::sync::mpsc::channel();
    other.grab_server().unwrap().check().unwrap();
    let path = root.path().join("controller-seat");
    let other = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(35));
        std::fs::remove_file(path).unwrap();
        other.ungrab_server().unwrap().check().unwrap();
        other
    });
    backend.begin_output_batch();
    let result = crate::worker::drain(&mut engine, &mut backend, &tx);
    let _other = other.join().unwrap();
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        [routed(InputPhase::Cancel), InputEvent::BottomIdle]
    );
    assert_eq!(result, Err(OutputLoss::SeatUnavailable));
    assert!(backend.seat_revoked(Instant::now()));
}
