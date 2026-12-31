use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, os::unix::fs::PermissionsExt, thread};
use uuid::Uuid;
use wdeck_input::{
    BottomAction, BottomState, InputCommand, InputEvent, InputOptions, Key, MouseButton, Preset,
    Target,
};
use wdeck_launcher::{launch, LaunchSpec, ProcessMatch, Runner};
use wdeck_platform::{Command as PlatformCommand, Event, Platform, WindowInfo};

const APP_ID: u32 = 424011;
const BOTTOM_APP_ID: u32 = 424012;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until<T>(description: &str, mut poll: impl FnMut() -> Option<T>) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let Some(value) = poll() {
            return Ok(value);
        }
        thread::sleep(Duration::from_millis(20));
    }
    bail!("timed out waiting for {description}");
}

fn report(directory: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(directory.join("x11-result.json")).ok()?).ok()
}

fn count(value: &Value, field: &str) -> u64 {
    value[field].as_u64().unwrap()
}

fn locate(platform: &Platform, xid: u32) -> Result<WindowInfo> {
    until("window observation", || {
        let _ = platform.commands.send(PlatformCommand::Scan);
        platform.events.try_iter().find_map(|event| match event {
            Event::Windows(windows) => windows.into_iter().find(|window| window.window == xid),
            _ => None,
        })
    })
}

fn prepare(path: &Path, program: &Path) -> Result<()> {
    fs::create_dir(path)?;
    fs::copy(program, path.join("x11_window.py"))?;
    fs::write(path.join("wdeck-fixture.marker"), b"WDECK-FIXTURE-1\n")?;
    Ok(())
}

fn run() -> Result<()> {
    let root =
        PathBuf::from(std::env::var_os("WD_FIXTURE_RUN_DIR").context("fixture scratch directory")?);
    let fixture = PathBuf::from(std::env::var_os("WD_FIXTURE_X11_PY").context("fixture source")?);
    let main_display = std::env::var("DISPLAY").context("main Xvfb")?;
    let bottom_display = std::env::var("WD_FIXTURE_BOTTOM_DISPLAY").context("bottom Xvfb")?;
    ensure!(
        main_display != bottom_display,
        "expected two private Xvfb servers"
    );

    let game = root.join("main");
    let bottom = root.join("bottom");
    prepare(&game, &fixture)?;
    prepare(&bottom, &fixture)?;
    let wrapper = game.join("launch");
    fs::write(&wrapper, "#!/bin/sh\nexec /usr/bin/python3 -B ./x11_window.py --directory . --launcher --app-id 424011 --lifetime 60\n")?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let spec = LaunchSpec {
        install_id: Uuid::new_v4(),
        install_root: game.clone(),
        working_dir: None,
        entry: "launch".into(),
        args: Vec::new(),
        locale: None,
        prefix_root: root.join("prefixes"),
        runner: Runner::Native,
        expected_runtime: None,
        cgroup: None,
    };
    let mut run = launch(&spec)?;
    ensure!(run.wait()?.success(), "fixture launcher wrapper failed");
    let initial = until("detached window", || report(&game))?;
    let pid = count(&initial, "pid") as u32;
    let xid = count(&initial, "xid") as u32;
    let evidence = until("detached run token", || {
        run.processes()
            .ok()?
            .into_iter()
            .find(|entry| entry.identity.pid == pid && entry.matched_by == ProcessMatch::RunToken)
    })?;
    ensure!(
        evidence.process_group == pid && count(&initial, "session") == u64::from(pid),
        "fixture did not leave its wrapper's process group"
    );
    ensure!(
        evidence.identity.start_ticks >= run.identity().root.start_ticks,
        "stale process identity"
    );
    let hash = format!(
        "{:x}",
        Sha256::digest(run.identity().run_id.to_string().as_bytes())
    );
    ensure!(
        initial["run_token_sha256"] == hash,
        "application did not retain the assigned token"
    );

    let mut bottom_child = ChildGuard(
        Command::new("/usr/bin/python3")
            .args([
                "-B",
                "x11_window.py",
                "--role",
                "bottom",
                "--lifetime",
                "60",
                "--app-id",
                "424012",
            ])
            .current_dir(&bottom)
            .env("DISPLAY", &bottom_display)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?,
    );
    let bottom_initial = until("bottom fixture window", || report(&bottom))?;
    let bottom_xid = count(&bottom_initial, "xid") as u32;
    let platform = wdeck_platform::spawn(Some(main_display.clone()))?;
    let secondary = wdeck_platform::spawn(Some(bottom_display))?;
    let window = locate(&platform, xid)?;
    let monitor_window = locate(&secondary, bottom_xid)?;
    ensure!(
        window.pid == pid && window.app_id == APP_ID && window.supports_delete,
        "main window identity is inconsistent"
    );
    ensure!(
        monitor_window.pid == bottom_child.0.id() && monitor_window.app_id == BOTTOM_APP_ID,
        "bottom window identity is inconsistent"
    );
    platform.commands.send(PlatformCommand::Focus {
        generation: 1,
        window: xid,
        app_id: APP_ID,
    })?;
    until("main focus receipt", || {
        platform.events.try_iter().find(
            |event| matches!(event, Event::Focused { generation: 1, window } if *window == xid),
        )
    })?;
    secondary.commands.send(PlatformCommand::Focus {
        generation: 1,
        window: bottom_xid,
        app_id: BOTTOM_APP_ID,
    })?;
    until("bottom focus receipt on the separate display", || {
        secondary.events.try_iter().find(|event| {
            matches!(event, Event::Focused { generation: 1, window } if *window == bottom_xid)
        })
    })?;
    let focus_events = |value: &Value| (count(value, "focus_in"), count(value, "focus_out"));
    let (main_start, bottom_start) = until("focus events on both displays", || {
        let main = report(&game)?;
        let secondary = report(&bottom)?;
        (main["keyboard_focused"] == true && secondary["keyboard_focused"] == true)
            .then_some((main, secondary))
    })?;
    let original_focus = (focus_events(&main_start), focus_events(&bottom_start));
    let main_motion = count(&main_start, "motion");
    let bottom_motion = count(&bottom_start, "motion");
    // Private Xvfb has no compositor. Supply the base-window acknowledgement
    // that the production input worker expects in a Gamescope game session.
    let synthetic_focus = std::env::var_os("WD_FIXTURE_BARE_X11").is_none();
    if synthetic_focus {
        let status = Command::new("/usr/bin/xprop")
            .args([
                "-root",
                "-f",
                "GAMESCOPE_FOCUSED_WINDOW",
                "32c",
                "-set",
                "GAMESCOPE_FOCUSED_WINDOW",
            ])
            .arg(xid.to_string())
            .status()?;
        ensure!(
            status.success(),
            "could not set synthetic base-window acknowledgement"
        );
    }

    let input = wdeck_input::spawn(InputOptions {
        system_keys: Default::default(),
        display: Some(main_display),
        devices: Vec::new(),
    })?;
    input.send(InputCommand::BeginFocus { generation: 1, seat_sequence: None})?;
    until("input focus fence", || {
        input
            .events
            .try_iter()
            .find(|event| matches!(event, InputEvent::Stopped { generation: 1 }))
    })?;
    input.send(InputCommand::ConfirmFocus {
        seat_sequence: None,
        keyboard_capture: None,
        generation: 1,
        target: Target::Game { window: xid },
        preset: Preset::desktop(),
    })?;
    until("input target ready", || {
        input
            .events
            .try_iter()
            .find(|event| matches!(event, InputEvent::FocusReady { generation: 1 }))
    })?;
    let contact = |sequence, count| InputCommand::BottomContacts {
        generation: 1,
        sequence,
        count,
        editor: None,
    };
    let action = |sequence, action| InputCommand::BottomAction {
        generation: 1,
        sequence,
        action,
    };
    input.send(InputCommand::SetBottomState(BottomState::Off))?;
    input.send(contact(1, 1))?;
    let event = until("first touch requests wake", || {
        input
            .events
            .try_iter()
            .find(|event| matches!(event, InputEvent::BottomWake { .. }))
    })?;
    let InputEvent::BottomWake { request } = event else {
        unreachable!()
    };
    input.send(InputCommand::BottomBrightness {
        request,
        restored: true,
    })?;
    for pressed in [true, false] {
        input.send(action(
            1,
            BottomAction::Key {
                key: Key::F7,
                pressed,
            },
        ))?;
        input.send(action(
            1,
            BottomAction::MouseButton {
                button: MouseButton::Right,
                pressed,
            },
        ))?;
    }
    input.send(action(
        1,
        BottomAction::Scroll {
            horizontal: 0,
            vertical: -1,
        },
    ))?;
    input.send(contact(1, 0))?;
    input.send(contact(2, 1))?;
    input.send(action(2, BottomAction::Move { dx: 18, dy: 12 }))?;
    input.send(action(
        2,
        BottomAction::Key {
            key: Key::F6,
            pressed: true,
        },
    ))?;
    input.send(action(
        2,
        BottomAction::Key {
            key: Key::F6,
            pressed: false,
        },
    ))?;
    input.send(action(
        2,
        BottomAction::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
    ))?;
    input.send(action(
        2,
        BottomAction::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        },
    ))?;
    input.send(contact(2, 0))?;
    let delivered = until("main window's motion, key and click counters", || {
        let value = report(&game)?;
        (count(&value, "f6_up") >= 1
            && count(&value, "left_up") >= 1
            && count(&value, "motion") > main_motion)
            .then_some(value)
    })?;
    let verify_touch = |main: &Value, secondary: &Value| -> Result<()> {
        let next_touch = ["f6_down", "f6_up", "left_down", "left_up"];
        let first_touch = [
            "f7_down",
            "f7_up",
            "right_down",
            "right_up",
            "wheel_up",
            "wheel_down",
        ];
        for field in next_touch {
            ensure!(
                count(main, field) == 1,
                "expected exactly one routed input for {field}"
            );
        }
        for field in first_touch {
            ensure!(
                count(main, field) == 0,
                "first touch leaked input for {field}"
            );
        }
        for field in next_touch.into_iter().chain(first_touch) {
            ensure!(
                count(secondary, field) == 0,
                "unexpected input on bottom display for {field}"
            );
        }
        ensure!(
            count(main, "motion") > main_motion,
            "main display missed pointer motion"
        );
        ensure!(
            count(secondary, "motion") == bottom_motion,
            "pointer moved on bottom display"
        );
        ensure!(
            main["keyboard_focused"] == true
                && secondary["keyboard_focused"] == true
                && (focus_events(main), focus_events(secondary)) == original_focus,
            "bottom input changed keyboard focus on either display"
        );
        Ok(())
    };
    let secondary_report = report(&bottom).context("bottom report")?;
    verify_touch(&delivered, &secondary_report)?;
    input.send(InputCommand::Shutdown)?;
    input.thread.join().expect("input thread completes");
    platform.commands.send(PlatformCommand::Close {
        window: xid,
        lifetime: window.lifetime,
        pid,
        start_time: evidence.identity.start_ticks,
    })?;
    secondary.commands.send(PlatformCommand::Close {
        window: bottom_xid,
        lifetime: monitor_window.lifetime,
        pid: bottom_child.0.id(),
        start_time: monitor_window
            .start_time
            .context("missing bottom window identity")?,
    })?;
    let closed = until("WM_DELETE_WINDOW closes the detached main window", || {
        let value = report(&game)?;
        (value["normal_close"] == true && value["phase"] == "closed").then_some(value)
    })?;
    let bottom_close = until("bottom WM_DELETE_WINDOW", || {
        let value = report(&bottom)?;
        (value["normal_close"] == true && value["phase"] == "closed").then_some(value)
    })?;
    verify_touch(&closed, &bottom_close)
        .context("final touch and focus reports before window destruction")?;
    ensure!(
        bottom_child.0.wait()?.success(),
        "bottom fixture failed to exit normally"
    );
    until("detached process is no longer owned", || {
        (!run
            .processes()
            .ok()?
            .iter()
            .any(|item| item.identity.pid == pid))
        .then_some(())
    })?;
    for backend in [platform, secondary] {
        backend.commands.send(PlatformCommand::Shutdown)?;
        backend.thread.join().unwrap();
    }
    fs::write(
        root.join("headless-result.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "wrapper_exited_before_child": true, "process_match": evidence.matched_by,
            "first_touch_consumed": true, "synthetic_gamescope_focus_property": synthetic_focus,
            "main_and_bottom_focus_preserved_during_touch": true,
            "main": closed, "bottom": bottom_close,
        }))?,
    )?;
    println!("PASS: detached token, first-touch wake, next-touch main-display input, focus preserved on both displays, and WM_DELETE_WINDOW");
    Ok(())
}

fn main() -> Result<()> {
    run()
}
