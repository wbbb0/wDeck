use super::*;
use platform::WindowKind;

fn window(window: u32) -> WindowInfo {
    WindowInfo {
        window,
        ..tasks::tests::window()
    }
}

#[test]
fn only_application_top_levels_can_be_new_window_candidates() {
    let normal = window(42);
    assert!(application(&normal));
    for kind in [WindowKind::Dialog, WindowKind::ImplicitNormal] {
        assert!(application(&WindowInfo {
            kind,
            ..normal.clone()
        }));
    }
    for kind in [WindowKind::Other, WindowKind::Menu, WindowKind::Tooltip] {
        assert!(!application(&WindowInfo {
            kind,
            ..normal.clone()
        }));
    }
    for invalid in [
        WindowInfo {
            override_redirect: true,
            modal: true,
            ..normal.clone()
        },
        WindowInfo {
            pid_verified: false,
            ..normal.clone()
        },
        WindowInfo {
            kind: WindowKind::Unknown,
            supports_delete: false,
            ..normal.clone()
        },
        WindowInfo {
            start_time: None,
            ..normal.clone()
        },
        WindowInfo {
            app_id: Role::Files.app_id(),
            ..normal.clone()
        },
        WindowInfo {
            overlay: true,
            ..normal
        },
    ] {
        assert!(!application(&invalid));
    }
}

fn snapshot(
    core: &mut Core,
    windows: &[WindowInfo],
    mapped: &[u32],
    retired: &[u32],
) -> Result<()> {
    core.display(X::WindowChanges {
        changes: WindowChanges {
            generation: core.focus.compositor,
            mapped: mapped.into(),
            retired: retired.into(),
            before_request: 0,
        },
        request: None,
        windows: windows.to_vec(),
    })
}

// The actor receives synthetic inventories. Complete only the candidate the
// session actually requested, using the normal verification/commit boundary.
fn finish(core: &mut Core, window: u32) -> Result<()> {
    assert_eq!(core.focus.phase, Phase::Release);
    assert!(!core.focus.confirmed);
    assert_eq!(core.focus.target.as_ref().unwrap().base.window, window);
    core.focus.commands();
    core.focus.phase = Phase::Verify;
    if core.focus.target.as_ref().unwrap().base.role == Some(Role::Home) {
        // This synthetic Home does not have an actual first-frame worker.
        let scene = core.focus.commit(core.focus.compositor).unwrap();
        core.activated(scene)?;
    } else {
        core.display(X::FocusVerified {
            generation: core.focus.compositor,
            windows: core.tasks.windows.clone(),
        })?;
    }
    assert!(
        core.focus.confirmed,
        "target {window} phase {:?}",
        core.focus.phase
    );
    assert_eq!(core.focus.base().unwrap().window, window);
    Ok(())
}

#[test]
fn automatic_launch_filters_before_ranking_without_changing_manual_selection() {
    let mut tasks = Tasks::default();
    let normal = window(40);
    tasks.groups.insert(
        "steam".into(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: normal.pid,
            start_ticks: normal.start_time.unwrap(),
        }],
    );
    tasks.windows = vec![
        WindowInfo {
            kind: WindowKind::Unknown,
            supports_delete: false,
            ..window(50)
        },
        WindowInfo {
            kind: WindowKind::Other,
            modal: true,
            ..window(60)
        },
        WindowInfo {
            kind: WindowKind::Dialog,
            override_redirect: true,
            ..window(70)
        },
    ];
    assert!(tasks.launch_target("steam").is_none());
    tasks.windows.push(normal);
    assert_eq!(tasks.launch_target("steam").unwrap().window, 40);
    assert_eq!(tasks.target("steam", |_| false).unwrap().window, 70);
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_merge_explicit_activations_with_maps_before_revoking_focus() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    core.managed = true;
    let steam = |id| WindowInfo {
        app_id: 769,
        ..window(id)
    };
    let main = steam(30);
    let settings = steam(31);
    core.tasks.bind("steam", Some(769));
    core.tasks.groups.insert(
        "steam".into(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: main.pid,
            start_ticks: main.start_time.unwrap(),
        }],
    );
    for (before, valid, late, expected, previous) in [
        (1, true, false, 31, 32),
        (0, true, false, 32, 31),
        (1, false, false, 32, 30),
        (1, true, true, 31, 30),
    ] {
        core.focus_guard.windows = Visits::default();
        core.focus.epoch += 1;
        core.focus.compositor += 2;
        core.focus.phase = Phase::Idle;
        core.focus.confirmed = true;
        core.focus.target = None;
        core.tasks.windows = vec![main.clone(), settings.clone()];
        let base = core.tasks.mapped_target(&main, |_| false).unwrap();
        core.remember_window(&base);
        core.focus.current = Some(Scene { base, layer: None });
        let mut windows = core.tasks.windows.clone();
        windows.push(if late {
            WindowInfo {
                pid: 80,
                supports_delete: false,
                ..steam(32)
            }
        } else {
            steam(32)
        });
        let epoch = core.focus.epoch;
        core.display(X::WindowChanges {
            changes: WindowChanges {
                generation: core.focus.compositor,
                mapped: vec![32],
                before_request: before,
                ..Default::default()
            },
            request: Some(platform::Activation {
                generation: core.focus.compositor,
                base: 30,
                app_id: 769,
                window: if valid { 31 } else { 99 },
            }),
            windows,
        })?;
        assert_eq!(core.focus.epoch, epoch + 1);
        assert_eq!(core.focus.target.as_ref().unwrap().base.window, expected);
        assert_eq!(core.focus_guard.windows.recent[1].1.window, previous);
        assert!(core.focus_guard.windows.unresolved.is_none());
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_return_in_map_order_across_tasks_and_overlapping_handoffs() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    let home = core.focus.base().unwrap().clone();
    let identity = core.ui.fixture_window(Role::Home, home.window);
    let mut windows = vec![
        WindowInfo {
            app_id: home.app_id,
            pid: identity.pid,
            start_time: Some(identity.start_ticks),
            ..window(home.window)
        },
        window(100),
    ];
    core.managed = true;
    core.focus.compositor = 2;
    core.display(X::Windows(windows.clone()))?;
    core.remember_window(&home);
    assert!(
        core.focus.target.is_none(),
        "do not focus initial inventory"
    );
    // Same process, no Steam ID. XIDs are deliberately not in map order.
    windows.extend([window(30), window(20), window(10)]);
    let epoch = core.focus.epoch;
    snapshot(&mut core, &windows, &[30, 20, 10], &[])?;
    assert_eq!(core.focus.epoch, epoch + 1);
    assert!(core
        .focus
        .target
        .as_ref()
        .unwrap()
        .base
        .task
        .starts_with("window:"));
    finish(&mut core, 10)?;
    for (removed, expected) in [(10, 20), (20, 30), (30, home.window)] {
        windows.retain(|w| w.window != removed);
        snapshot(&mut core, &windows, &[], &[removed])?;
        finish(&mut core, expected)?;
    }
    // Separate batches during automatic handoff, then B retires first.
    for id in [40, 50, 60] {
        windows.push(window(id));
        snapshot(&mut core, &windows, &[id], &[])?;
    }
    finish(&mut core, 60)?;
    windows.iter_mut().find(|w| w.window == 50).unwrap().mapped = false;
    snapshot(&mut core, &windows, &[], &[50])?;
    assert!(core.focus.target.is_none());
    windows.retain(|w| w.window != 60);
    snapshot(&mut core, &windows, &[], &[60])?;
    finish(&mut core, 40)?;
    // A process census can turn a switch-only window into a managed one.
    core.tasks.groups.insert(
        "steam".into(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: 12,
            start_ticks: 48,
        }],
    );
    core.find_launch()?;
    finish(&mut core, 40)?;
    assert_eq!(core.focus.base().unwrap().task, "steam");
    windows.push(window(22));
    snapshot(&mut core, &windows, &[22], &[])?;
    finish(&mut core, 22)?;
    let game = uuid::Uuid::new_v4().to_string();
    core.tasks.groups.insert(
        game.clone(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: 13,
            start_ticks: 72,
        }],
    );
    windows.push(WindowInfo {
        pid: 13,
        start_time: Some(72),
        ..window(23)
    });
    snapshot(&mut core, &windows, &[23], &[])?;
    finish(&mut core, 23)?;
    assert_eq!(core.focus.base().unwrap().task, game);
    // The launcher can announce exit before X11 destroys the game window.
    core.tasks.remove(&game);
    core.base_closed(&game)?;
    finish(&mut core, 22)?;
    // WM_DELETE only marks the selected window. Its sibling can immediately
    // return and open another window without waiting for a task timeout.
    core.send_close(
        crate::library::CloseRequest::Window {
            task: "steam".into(),
            window: 22,
            pid: 12,
            start_time: 48,
        },
        true,
    )?;
    assert_eq!(core.focus.closing, Some(22));
    windows.retain(|w| w.window != 22);
    snapshot(&mut core, &windows, &[], &[22])?;
    finish(&mut core, 40)?;
    assert!(!core.activity.closing("steam"));
    assert_eq!(core.focus.closing, None);
    // The same close request can hand off to a save prompt instead. Cancel
    // the prompt while the original parent remains mapped.
    core.send_close(
        crate::library::CloseRequest::Window {
            task: "steam".into(),
            window: 40,
            pid: 12,
            start_time: 48,
        },
        true,
    )?;
    assert!(core.activity.closing("steam"));
    windows.push(WindowInfo {
        kind: WindowKind::Dialog,
        transient_for: Some(40),
        ..window(25)
    });
    snapshot(&mut core, &windows, &[25], &[])?;
    finish(&mut core, 25)?;
    assert!(!core.activity.closing("steam"));
    assert_eq!(core.focus.closing, None);
    windows.retain(|w| w.window != 25);
    snapshot(&mut core, &windows, &[], &[25])?;
    finish(&mut core, 40)?;
    // A non-application window acquiring actual keyboard focus is still
    // excluded during the focus change and the subsequent recovery scan.
    windows.push(WindowInfo {
        kind: WindowKind::Other,
        modal: true,
        ..window(86)
    });
    snapshot(&mut core, &windows, &[86], &[])?;
    assert!(core.focus.target.is_none());
    core.display(X::ExternalFocus { window: Some(86) })?;
    finish(&mut core, 40)?;
    core.recover_scene(core.focus.current.clone().unwrap())?;
    core.display(X::Windows(windows.clone()))?;
    finish(&mut core, 40)?;
    windows.retain(|w| w.window != 86);
    windows.push(window(24));
    snapshot(&mut core, &windows, &[24], &[])?;
    finish(&mut core, 24)?;
    // Same XID reused for another process invalidates the old visit.
    windows.retain(|w| w.window != 24 && w.window != 40);
    windows.push(WindowInfo {
        pid: 77,
        start_time: Some(88),
        ..window(40)
    });
    snapshot(&mut core, &windows, &[], &[24])?;
    finish(&mut core, home.window)?;
    // A user switch invalidates earlier maps. Re-reading the same inventory
    // or a layer change is not a new map.
    windows.push(window(90));
    snapshot(&mut core, &windows, &[90], &[])?;
    core.go("home")?;
    windows.push(window(91));
    snapshot(&mut core, &windows, &[91], &[])?;
    finish(&mut core, home.window)?;
    core.display(X::Windows(windows.clone()))?;
    assert!(core.focus.target.is_none());
    core.focus.current.as_mut().unwrap().layer = Some(Layer::keyboard(123));
    windows.push(window(92));
    snapshot(&mut core, &windows, &[92], &[])?;
    assert!(core.focus.target.is_none());
    Ok(())
}
