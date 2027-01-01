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

fn present(core: &mut Core, scene: Scene) {
    core.focus.request(scene);
    core.focus.commands();
    core.focus.phase = Phase::Verify;
    let scene = core.focus.commit(core.focus.compositor).unwrap();
    core.focus_guard.windows.committed(&scene.base);
    core.remember_window(&scene.base);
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
fn automatic_and_manual_selection_reject_auxiliary_windows() {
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
    assert_eq!(tasks.target("steam", |_| false).unwrap().window, 40);
}

fn close_menu(core: &mut Core, windows: &[WindowInfo]) -> Result<u64> {
    let generation = core.focus.compositor;
    let mut with_menu = windows.to_vec();
    with_menu.push(WindowInfo {
        override_redirect: true,
        kind: WindowKind::Menu,
        ..window(130)
    });
    core.display(X::Windows(with_menu))?;
    core.display(X::ExternalFocus { window: Some(130) })?;
    assert!(core.focus_guard.menu_active(core.focus.epoch));
    snapshot(core, windows, &[], &[130])?;
    assert_eq!(core.map_generations(), Some(generation..=generation));
    assert_ne!(core.focus.compositor, generation);
    Ok(generation)
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_confirmations_and_layer_returns_keep_the_last_real_dialog() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    core.managed = true;
    core.theme.reduced = true;
    let task = "app:fixture";
    let parent = window(40);
    let mut windows = vec![parent.clone()];
    core.tasks.windows = windows.clone();
    core.tasks.groups.insert(
        task.into(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: parent.pid,
            start_ticks: parent.start_time.unwrap(),
        }],
    );
    core.tasks.prune_windows();
    let base = core.tasks.target(task, |_| false).unwrap();
    present(&mut core, Scene { base, layer: None });
    let close = |core: &mut Core| {
        core.send_close(
            crate::library::CloseRequest::Window {
                task: task.into(),
                life: core.tasks.life(&parent),
                window: parent.window,
                pid: parent.pid,
                start_time: parent.start_time.unwrap(),
            },
            true,
        )
    };
    let dialog = |xid| WindowInfo {
        kind: WindowKind::Dialog,
        transient_for: Some(parent.window),
        ..window(xid)
    };
    // An ignored WM_DELETE must stop gating other windows at timeout.
    close(&mut core)?;
    assert!(core
        .activity
        .expire_at(Instant::now() + Duration::from_secs(13)));
    windows.push(window(80));
    snapshot(&mut core, &windows, &[80], &[])?;
    finish(&mut core, 80)?;
    windows.pop();
    snapshot(&mut core, &windows, &[], &[80])?;
    finish(&mut core, 40)?;
    close(&mut core)?;
    windows.extend([
        WindowInfo {
            kind: WindowKind::Other,
            modal: true,
            ..dialog(119)
        },
        WindowInfo {
            override_redirect: true,
            ..dialog(118)
        },
        WindowInfo {
            transient_for: Some(999),
            ..dialog(117)
        },
    ]);
    windows.push(WindowInfo {
        transient_for: Some(parent.window),
        ..window(116)
    });
    snapshot(&mut core, &windows, &[119, 118, 117, 116], &[])?;
    assert!(core.focus.target.is_none());
    assert!(core.activity.closing(task));
    let generation = core.focus.compositor;
    core.display(X::ExternalFocus { window: Some(117) })?;
    finish(&mut core, 40)?;
    core.display(X::FocusVerified {
        generation,
        windows: windows.clone(),
    })?;
    assert_eq!(core.focus.base().unwrap().window, 40);
    assert!(core.activity.closing(task));
    core.display(X::ExternalFocus { window: Some(116) })?;
    finish(&mut core, 40)?;
    assert!(core.activity.closing(task));
    windows.extend([dialog(90), dialog(70)]);
    let epoch = core.focus.epoch;
    snapshot(&mut core, &windows, &[90, 70], &[])?;
    assert_eq!(core.focus.epoch, epoch + 1);
    finish(&mut core, 70)?;
    assert!(!core.activity.closing(task));
    assert!(core.closing_parent().is_none());
    windows.retain(|w| w.window < 100);
    snapshot(&mut core, &windows, &[], &[116, 117, 118, 119])?;
    assert_eq!(core.tasks.target(task, |_| false).unwrap().window, 70);

    // Both a menu and a sidebar must reveal the same confirmed dialog.
    close_menu(&mut core, &windows)?;
    core.display(X::Windows(windows.clone()))?;
    finish(&mut core, 70)?;
    let base = core.focus.base().unwrap().clone();
    present(
        &mut core,
        Scene {
            base,
            layer: Some(Layer::new(Role::Shell, 999, false)),
        },
    );
    core.return_from_layer()?;
    finish(&mut core, 70)?;

    // There was no new compositor command between menu suspension and
    // recovery. A second batch from the original source is still current.
    let generation = close_menu(&mut core, &windows)?;
    windows.push(dialog(50));
    core.display(X::WindowChanges {
        changes: WindowChanges {
            generation,
            mapped: vec![50],
            ..Default::default()
        },
        windows: windows.clone(),
        request: None,
    })?;
    finish(&mut core, 50)?;
    for (removed, next) in [(50, 70), (70, 40)] {
        windows.retain(|w| w.window != removed);
        snapshot(&mut core, &windows, &[], &[removed])?;
        finish(&mut core, next)?;
    }

    windows.retain(|w| w.window != 90);
    snapshot(&mut core, &windows, &[], &[90])?;
    assert!(core.focus.target.is_none());

    // A scan without map order may identify one direct prompt, never pick
    // between two candidates by window number.
    close(&mut core)?;
    windows.extend([dialog(90), dialog(70)]);
    core.display(X::Windows(windows.clone()))?;
    assert!(core.focus.target.is_none());
    assert!(core.activity.closing(task));
    windows.retain(|w| w.window != 90);
    core.display(X::Windows(windows.clone()))?;
    finish(&mut core, 70)?;
    windows.retain(|w| w.window != 70);
    snapshot(&mut core, &windows, &[], &[70])?;
    finish(&mut core, 40)?;

    // No map order between these prompts. An actual X focus edge chooses
    // one of them, but it may not displace a protected layer.
    close(&mut core)?;
    windows.extend([dialog(90), dialog(70)]);
    core.display(X::Windows(windows.clone()))?;
    core.focus.current.as_mut().unwrap().layer = Some(Layer::keyboard(123));
    assert!(core
        .external_confirmation(core.focus.base().unwrap(), Some(90))
        .is_none());
    core.route_windows(None, None, None)?;
    assert!(core.closing_parent().is_some());
    core.focus.current.as_mut().unwrap().layer = None;
    core.display(X::ExternalFocus { window: Some(90) })?;
    finish(&mut core, 90)?;
    assert!(!core.activity.closing(task));
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_close_detaches_on_departure_and_retires_on_reuse() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    core.managed = true;
    let task = "app:fixture";
    let parent = window(40);
    let other = WindowInfo {
        pid: 13,
        start_time: Some(72),
        ..window(50)
    };
    let mut windows = vec![parent.clone(), other.clone()];
    for (id, win) in [(task, &parent), ("app:other", &other)] {
        core.tasks.groups.insert(
            id.into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: win.pid,
                start_ticks: win.start_time.unwrap(),
            }],
        );
    }
    core.tasks.windows = windows.clone();
    core.prune_windows();
    core.go(task)?;
    finish(&mut core, 40)?;
    let close = |core: &mut Core| {
        core.send_close(
            crate::library::CloseRequest::Window {
                task: task.into(),
                window: parent.window,
                pid: parent.pid,
                start_time: parent.start_time.unwrap(),
                life: core.tasks.life(&parent),
            },
            true,
        )
    };
    close(&mut core)?;
    core.go("app:other")?;
    finish(&mut core, 50)?;
    assert!(core.activity.closing(task));
    windows.push(WindowInfo {
        window: 51,
        ..other.clone()
    });
    snapshot(&mut core, &windows, &[51], &[])?;
    finish(&mut core, 51)?;
    core.go(task)?;
    finish(&mut core, 40)?;
    assert!(core.closing_parent().is_none());
    assert!(core.activity.closing(task));
    let life = core.tasks.life(&parent);
    snapshot(&mut core, &windows, &[40], &[40])?;
    assert_ne!(core.tasks.life(&parent), life);
    assert!(!core.activity.closing(task));
    finish(&mut core, 40)?;
    close(&mut core)?;
    let group = core.tasks.groups.remove(task).unwrap();
    core.tasks.groups.insert("app:replacement".into(), group);
    core.prune_windows();
    assert!(!core.activity.closing(task));
    Ok(())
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
        core.tasks.windows = vec![main.clone(), settings.clone()];
        let base = core.tasks.mapped_target(&main, |_| false).unwrap();
        present(&mut core, Scene { base, layer: None });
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
fn frame_actor_windows_game_bootstrap_maps_do_not_visit_the_steam_client() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    let home = core.focus.current.clone().unwrap();
    let identity = core.ui.fixture_window(Role::Home, home.base.window);
    let home_window = WindowInfo {
        app_id: home.base.app_id,
        pid: identity.pid,
        start_time: Some(identity.start_ticks),
        ..window(home.base.window)
    };
    let game = tasks::tests::steam_record();
    let id = game.id();
    core.games.push(game);
    core.managed = true;
    core.theme.reduced = true;
    core.steam_icon = Some("steam".into());
    core.tasks.bind("steam", Some(769));
    core.tasks.steam_ready = true;
    let access = |core: &mut Core| {
        core.track_playtime();
        core.db.query_row(
            "SELECT coalesce(max(at), 0) FROM application_visits WHERE id=?1",
            [STEAM_APP_ID],
            |row| row.get::<_, i64>(0),
        )
    };
    let mut previous = 0;
    // Known at map time, promoted from a foreign window, and unresolved
    // until the launcher reports the owner of a window without WM_DELETE.
    for (xid, known, closeable, failed) in [
        (41, true, true, false),
        (42, false, true, false),
        (43, false, false, false),
        (44, false, true, true),
        (45, false, false, true),
    ] {
        present(&mut core, home.clone());
        core.tasks.groups.remove("steam");
        core.display(X::Windows(vec![home_window.clone()]))?;
        assert_eq!(access(&mut core)?, previous);
        let steam = WindowInfo {
            app_id: 769,
            supports_delete: closeable,
            ..window(xid)
        };
        let register = |tasks: &mut Tasks| {
            tasks.groups.insert(
                "steam".into(),
                vec![wdeck_launcher::ProcessIdentity {
                    pid: steam.pid,
                    start_ticks: steam.start_time.unwrap(),
                }],
            );
        };
        if known {
            register(&mut core.tasks);
        }
        core.pending_launch.insert(id.clone(), Instant::now());
        core.monitor
            .game_launches
            .insert(id.clone(), library::GameLaunch::for_steam(&core.tasks));
        assert!(core.show_launch_card(&id, Some("等待")));
        if !known {
            assert!(core.dismiss_launch_card());
        }
        snapshot(
            &mut core,
            &[home_window.clone(), steam.clone()],
            &[xid],
            &[],
        )?;
        if !known {
            if closeable {
                finish(&mut core, xid)?;
                assert!(core.focus.base().unwrap().task.starts_with("window:"));
            } else {
                assert!(core.focus.target.is_none());
            }
            assert_eq!(access(&mut core)?, previous);
            if failed {
                if closeable {
                    // A sidebar changes the input epoch, not the base window.
                    let mut sidebar = core.focus.current.clone().unwrap();
                    sidebar.layer = Some(Layer::new(Role::Shell, 711, false));
                    present(&mut core, sidebar.clone());
                    assert_eq!(access(&mut core)?, previous);
                    sidebar.layer = None;
                    present(&mut core, sidebar);
                }
                core.runtime(run::Update::Error(id.clone(), "启动失败"))?;
                assert!(!core.monitor.game_launches.contains_key(&id));
            }
            register(&mut core.tasks);
            core.find_launch()?;
        }
        assert_eq!(access(&mut core)?, previous);
        finish(&mut core, xid)?;
        assert_eq!(core.focus.base().unwrap().task, "steam");
        assert_eq!(access(&mut core)?, previous);
        if known {
            assert!(core.launch_focused(&id));
            assert_eq!(access(&mut core)?, previous);
        }
        present(&mut core, home.clone());
        assert_eq!(access(&mut core)?, previous);
        core.go("steam")?;
        finish(&mut core, xid)?;
        let now = access(&mut core)?;
        assert!(now > previous, "explicit client switch must count");
        previous = now;
        core.launch_focused(&id);
        assert_eq!(access(&mut core)?, previous);
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_steam_origin_never_excludes_another_app_or_reused_xid() -> Result<()> {
    for replace in [None, Some(false), Some(true)] {
        with_parent(|core| {
            let id = tasks::tests::steam_record().id();
            core.monitor
                .game_launches
                .insert(id.clone(), library::GameLaunch::for_steam(&core.tasks));
            let mut w = WindowInfo {
                pid: 31,
                ..window(51)
            };
            let parent = core.tasks.windows[0].clone();
            snapshot(core, &[parent.clone(), w.clone()], &[w.window], &[])?;
            finish(core, w.window)?;
            assert!(core.focus.base().unwrap().task.starts_with("window:"));
            core.track_playtime();
            assert!(core.launch_focused(&id));
            let (task, app) = if let Some(retired) = replace {
                if retired {
                    w.pid += 1;
                    snapshot(core, &[parent, w.clone()], &[w.window], &[w.window])?;
                    finish(core, w.window)?;
                } else {
                    w.lifetime += 1;
                    core.display(X::Windows(vec![parent, w.clone()]))?;
                }
                core.steam_icon = Some("steam".into());
                core.tasks.steam_ready = true;
                ("steam", STEAM_APP_ID)
            } else {
                core.apps.push(wdeck_browse::DesktopApp {
                    id: "editor.desktop".into(),
                    title: "Editor".into(),
                    icon: String::new(),
                    comment: String::new(),
                    path: Default::default(),
                });
                ("app:editor.desktop", "editor.desktop")
            };
            core.tasks.bind(task, None);
            core.tasks.groups.insert(
                task.into(),
                vec![wdeck_launcher::ProcessIdentity {
                    pid: w.pid,
                    start_ticks: w.start_time.unwrap(),
                }],
            );
            core.find_launch()?;
            finish(core, w.window)?;
            assert_eq!(core.focus.base().unwrap().task, task);
            core.track_playtime();
            let actual: String =
                core.db
                    .query_row("SELECT id FROM application_visits", [], |r| r.get(0))?;
            assert_eq!(actual, app);
            Ok(())
        })?;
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
    core.display(X::Windows(windows.clone()))?;
    present(
        &mut core,
        Scene {
            base: home.clone(),
            layer: None,
        },
    );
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
            life: core.tasks.life(&window(22)),
            window: 22,
            pid: 12,
            start_time: 48,
        },
        true,
    )?;
    assert_eq!(core.closing_parent().unwrap().window, 22);
    windows.retain(|w| w.window != 22);
    snapshot(&mut core, &windows, &[], &[22])?;
    finish(&mut core, 40)?;
    assert!(!core.activity.closing("steam"));
    assert!(core.closing_parent().is_none());
    // The same close request can hand off to a save prompt instead. Cancel
    // the prompt while the original parent remains mapped.
    core.send_close(
        crate::library::CloseRequest::Window {
            task: "steam".into(),
            life: core.tasks.life(&window(40)),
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
    assert!(core.closing_parent().is_none());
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
    let previous = core.focus.compositor;
    core.go("home")?;
    windows.push(window(91));
    snapshot(&mut core, &windows, &[91], &[])?;
    finish(&mut core, home.window)?;
    core.display(X::WindowChanges {
        changes: WindowChanges {
            generation: previous,
            mapped: vec![91],
            ..Default::default()
        },
        windows: windows.clone(),
        request: None,
    })?;
    assert!(core.focus.target.is_none());
    core.display(X::Windows(windows.clone()))?;
    assert!(core.focus.target.is_none());
    core.focus.current.as_mut().unwrap().layer = Some(Layer::keyboard(123));
    windows.push(window(92));
    snapshot(&mut core, &windows, &[92], &[])?;
    assert!(core.focus.target.is_none());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_picker_and_return_use_only_confirmed_live_visits() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    core.managed = true;
    core.theme.reduced = true;
    let task = "app:fixture";
    let first = window(90);
    core.tasks.groups.insert(
        task.into(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: first.pid,
            start_ticks: first.start_time.unwrap(),
        }],
    );
    core.tasks.windows = vec![first.clone(), window(70), window(30)];
    core.tasks.prune_windows();
    let enter = |core: &mut Core, xid| -> Result<()> {
        let base = core.tasks.mapped_target(&window(xid), |_| false).unwrap();
        core.pin_switcher_origin(&base);
        let s = Scene {
            base,
            layer: Some(Layer::new(Role::Switcher, 999, false)),
        };
        present(core, s.clone());
        core.activated(s)
    };
    core.go(task)?;
    finish(&mut core, 90)?;
    core.request_window(Scene {
        base: core.tasks.mapped_target(&window(70), |_| false).unwrap(),
        layer: None,
    })?;
    let late = core.focus.compositor;
    assert_eq!(core.tasks.owned_window(task).unwrap().window, 90);
    finish(&mut core, 70)?;
    let revision = core.tasks.revision(task).unwrap();
    let key = core.tasks.life(&first);
    enter(&mut core, 70)?;
    assert_eq!(core.tasks.revision(task), Some(revision));
    assert_eq!(core.window_options(task, revision).len(), 3);
    core.choose_window(task, revision + 1, key)?;
    core.choose_window(task, revision, u64::MAX)?;
    assert!(core.focus.target.is_none());
    core.tasks.windows.reverse();
    core.tasks.prune_windows();
    core.choose_window(task, revision, key)?;
    assert_eq!(core.tasks.owned_window(task).unwrap().window, 70);
    let mut changed = core.tasks.windows.clone();
    changed.push(WindowInfo {
        modal: true,
        transient_for: Some(90),
        ..window(22)
    });
    assert!(!core.window_handoff_valid(&changed));
    core.display(X::FocusVerified {
        generation: late,
        windows: changed,
    })?;
    assert_eq!(core.tasks.owned_window(task).unwrap().window, 70);
    finish(&mut core, 90)?;
    assert_eq!(core.tasks.owned_window(task).unwrap().window, 90);
    enter(&mut core, 90)?;
    // A base shown behind a layer is not a confirmed visit.
    let other = core.tasks.mapped_target(&window(70), |_| false).unwrap();
    let covered = Scene {
        base: other,
        layer: Some(Layer::new(Role::Switcher, 999, false)),
    };
    present(&mut core, covered.clone());
    core.activated(covered)?;
    assert_eq!(core.tasks.owned_window(task).unwrap().window, 90);
    core.tasks.select(task, 70);
    assert_eq!(core.switcher_target(task).unwrap().window, 70);
    assert_eq!(core.switcher_return().flatten().unwrap().window, 90);
    core.return_from_layer()?;
    finish(&mut core, 90)?;
    enter(&mut core, 90)?;
    let revision = core.tasks.revision(task).unwrap();
    let action = core.tasks.window_close(&first).unwrap();
    core.tasks.retire_windows(&[90]);
    core.tasks.prune_windows();
    assert_eq!(core.switcher_return().flatten().unwrap().window, 70);
    core.choose_window(task, revision, key)?;
    core.close(task, action)?;
    assert!(core.focus.target.is_none() && !core.activity.closing(task));
    let revision = core.tasks.revision(task).unwrap();
    core.focus.current = core.focus.current.as_ref().unwrap().with_sidebar(true);
    assert!(core.window_options(task, revision).is_empty());
    let old = core.tasks.groups[task].clone();
    core.tasks.remove(task);
    assert_eq!(core.switcher_return(), Some(None));
    core.tasks.groups.insert(task.into(), old);
    core.tasks.prune_windows();
    assert_eq!(core.switcher_return(), Some(None));
    Ok(())
}

fn with_parent(test: impl FnOnce(&mut Core) -> Result<()>) -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    core.managed = true;
    core.theme.reduced = true;
    let parent = window(40);
    core.tasks.groups.insert(
        "app:fixture".into(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: parent.pid,
            start_ticks: parent.start_time.unwrap(),
        }],
    );
    core.tasks.windows = vec![parent];
    core.tasks.prune_windows();
    core.go("app:fixture")?;
    finish(&mut core, 40)?;
    test(&mut core)
}

fn app_press(core: &mut Core, id: &str) -> Result<InputEvent> {
    use wdeck_input::{Binding, Button};
    let generation = core.focus.epoch;
    let mut preset = Preset::desktop();
    preset
        .fn_bindings
        .insert(Button::Down, Binding::SwitchApplication { id: id.into() });
    core.monitor.shortcuts.compile(&mut preset, generation)?;
    let Binding::System { action } = preset.fn_bindings[&Button::Down] else {
        panic!()
    };
    Ok(InputEvent::System { generation, action })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_shortcuts_home_uses_its_compiled_defaults_and_denies_modals() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, signals) = crossbeam_channel::unbounded();
    let (updates, clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    let pump = crate::frame::frame_pump(signals, clients);
    pump(&mut core, false)?;
    core.managed = true;
    core.monitor.sequence = 1;
    let (tx, rx) = bounded(1);
    core.run.requests = tx;
    desktop_fixture(&mut core, SYSTEM_MONITOR_ID);
    let generation = core.focus.epoch;
    let event = InputEvent::System {
        generation,
        action: wdeck_input::SystemAction::SwitchApplication {
            version: generation,
            index: 0,
        },
    };
    core.input(event.clone())?;
    assert!(
        matches!(rx.try_recv(),Ok(run::Start::Desktop(app,_,None)) if app.id == SYSTEM_MONITOR_ID)
    );
    let task = applications::task_id(SYSTEM_MONITOR_ID);
    assert_eq!(core.launching.as_deref(), Some(task.as_str()));
    assert!(core.waiting_launch().is_none());
    // The selected application may become ready after the user opens a modal.
    core.push(Role::Home, pages::View::Power)?;
    core.input(event)?;
    assert!(rx.is_empty());
    assert!(core.launching.is_none());
    core.back(Role::Home)?;
    let new = register_shortcut_window(&mut core, &task);
    let mut windows = core.tasks.windows.clone();
    windows.push(new);
    snapshot(&mut core, &windows, &[50], &[])?;
    std::thread::sleep(Duration::from_millis(110));
    core.find_launch()?;
    assert!(core.focus.confirmed && core.focus.valid(generation, Role::Home));
    assert!(!core.pending_launch.contains_key(&task));
    Ok(())
}

fn desktop_fixture(core: &mut Core, id: &str) {
    core.apps.push(wdeck_browse::DesktopApp {
        id: id.into(),
        title: id.into(),
        icon: String::new(),
        comment: String::new(),
        path: Default::default(),
    });
}

fn register_shortcut_window(core: &mut Core, task: &str) -> WindowInfo {
    let new = WindowInfo {
        pid: 13,
        start_time: Some(72),
        ..window(50)
    };
    core.tasks.groups.insert(
        task.into(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: new.pid,
            start_ticks: new.start_time.unwrap(),
        }],
    );
    new
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_shortcuts_one_request_one_handoff_and_shared_return() -> Result<()> {
    with_parent(|core| {
        core.monitor.sequence = 1;
        let (tx, rx) = bounded(1);
        core.run.requests = tx;
        let task = "app:monitor.desktop";
        desktop_fixture(core, "monitor.desktop");
        let press = app_press(core, "monitor.desktop")?;
        let epoch = core.focus.epoch;
        for (generation, version, index) in [
            (epoch - 1, epoch, 0),
            (epoch, epoch + 1, 0),
            (epoch, epoch, 1),
        ] {
            core.input(InputEvent::System {
                generation,
                action: wdeck_input::SystemAction::SwitchApplication { version, index },
            })?;
        }
        core.input(InputEvent::MappedSystem {
            generation: epoch,
            request: 1,
            action: wdeck_input::SystemAction::SwitchApplication {
                version: epoch,
                index: 0,
            },
        })?;
        assert!(rx.is_empty());
        core.input(press.clone())?;
        assert!(
            matches!(rx.try_recv(), Ok(run::Start::Desktop(app,_,None)) if app.id=="monitor.desktop")
        );
        let start = core.pending_launch[task];
        core.apps.clear();
        core.input(press.clone())?;
        assert_eq!(core.pending_launch[task], start);
        assert!(rx.is_empty());
        assert_eq!(core.waiting_launch(), None);
        let parent = core.tasks.windows[0].clone();
        let new = register_shortcut_window(core, task);
        snapshot(core, &[parent, new], &[50], &[])?;
        assert!(core.focus.confirmed);
        std::thread::sleep(Duration::from_millis(110));
        core.find_launch()?;
        finish(core, 50)?;
        assert!(!core.pending_launch.contains_key(task));
        core.input(press)?;
        assert!(core.focus.confirmed);
        // Removal from the catalog cannot block return or restoration.
        let back = app_press(core, "monitor.desktop")?;
        core.input(back)?;
        finish(core, 40)?;
        let restore = app_press(core, "monitor.desktop")?;
        core.input(restore)?;
        finish(core, 50)?;
        assert!(rx.is_empty());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_shortcuts_retire_late_maps_and_do_not_duplicate_windowless_tasks() -> Result<()> {
    with_parent(|core| {
        core.monitor.sequence = 1;
        let (tx, rx) = bounded(1);
        core.run.requests = tx;
        desktop_fixture(core, "busy.desktop");
        desktop_fixture(core, "audit.desktop");
        let missing = app_press(core, "absent.desktop")?;
        core.input(missing)?;
        assert!(rx.is_empty());
        core.tasks.groups.insert("app:busy.desktop".into(), vec![]);
        let busy = app_press(core, "busy.desktop")?;
        core.input(busy)?;
        assert!(rx.is_empty());
        let press = app_press(core, "audit.desktop")?;
        core.input(press)?;
        let task = "app:audit.desktop";
        assert_eq!(core.launching.as_deref(), Some(task));
        assert_eq!(rx.len(), 1);
        core.steam_icon = Some("steam".into());
        // A full queue retires the first intent without killing Session.
        let replace = app_press(core, STEAM_APP_ID)?;
        core.input(replace)?;
        assert!(core.launching.is_none() && !core.tasks.present("steam"));
        let parent = core.tasks.windows[0].clone();
        let new = register_shortcut_window(core, task);
        snapshot(core, &[parent, new], &[50], &[])?;
        assert!(!core.pending_launch.contains_key(task));
        assert_eq!(core.focus.base().unwrap().window, 40);
        assert!(core.focus.confirmed);
        assert!(matches!(rx.try_recv(), Ok(run::Start::Desktop(..))));
        let steam = app_press(core, STEAM_APP_ID)?;
        core.input(steam)?;
        assert!(matches!(rx.try_recv(), Ok(run::Start::Client)));
        assert!(core.pending_launch.contains_key("steam"));
        core.runtime(run::Update::SteamStarting)?;
        core.runtime(run::Update::Dispatched("steam".into()))?;
        core.pending_launch
            .insert("steam".into(), Instant::now() - run::LAUNCH_TIMEOUT);
        core.expire_launches()?;
        assert!(!core.pending_launch.contains_key("steam"));
        assert!(core.monitor.shortcut_starts.contains("steam"));
        let steam_window = WindowInfo {
            pid: 16,
            start_time: Some(71),
            app_id: 769,
            ..window(65)
        };
        core.tasks.steam_ready = true;
        core.tasks.groups.insert(
            "steam".into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: 16,
                start_ticks: 71,
            }],
        );
        let mut windows = core.tasks.windows.clone();
        windows.push(steam_window);
        snapshot(core, &windows, &[65], &[])?;
        assert!(core.focus.confirmed);
        assert_eq!(core.focus.base().unwrap().window, 40);
        assert!(!core.monitor.shortcut_starts.contains("steam"));
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_shortcuts_late_identity_after_switch_or_timeout_only_notifies() -> Result<()> {
    for switch in [true, false] {
        with_parent(|core| {
            core.monitor.sequence = 1;
            let (tx, rx) = bounded(1);
            core.run.requests = tx;
            let task = "app:slow.desktop";
            desktop_fixture(core, "slow.desktop");
            let press = app_press(core, "slow.desktop")?;
            core.input(press.clone())?;
            assert_eq!(rx.len(), 1);
            let parent = core.tasks.windows[0].clone();
            let other = WindowInfo {
                pid: 15,
                start_time: Some(8),
                ..window(62)
            };
            core.tasks.groups.insert(
                "app:other.desktop".into(),
                vec![wdeck_launcher::ProcessIdentity {
                    pid: 15,
                    start_ticks: 8,
                }],
            );
            // This map looks foreign until the launcher's process census.
            let early = WindowInfo {
                pid: 13,
                start_time: Some(72),
                title: "Slow".into(),
                supports_delete: true,
                ..window(50)
            };
            if switch {
                core.tasks
                    .groups
                    .get_mut(task)
                    .unwrap()
                    .push(wdeck_launcher::ProcessIdentity {
                        pid: 17,
                        start_ticks: 90,
                    });
            }
            let windows = [parent, other, early];
            snapshot(core, &windows, &[50], &[])?;
            assert!(core.focus.confirmed && core.focus.base().unwrap().window == 40);
            if switch {
                let chosen = app_press(core, "other.desktop")?;
                core.input(chosen)?;
                finish(core, 62)?;
            } else {
                let start = Instant::now() - run::LAUNCH_TIMEOUT;
                core.pending_launch.insert(task.into(), start);
                core.expire_launches()?;
                core.input(press)?;
                assert_eq!(core.pending_launch.get(task), Some(&start));
                assert_eq!(rx.len(), 1);
            }
            assert!(core.launching.is_none());
            register_shortcut_window(core, task);
            core.find_launch()?;
            assert!(!core.monitor.shortcut_starts.contains(task));
            assert!(core.focus.confirmed);
            assert_eq!(
                core.focus.base().unwrap().window,
                if switch { 62 } else { 40 }
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_shortcuts_block_external_modal_actions() -> Result<()> {
    with_parent(|core| {
        core.monitor.sequence = 1;
        let (tx, rx) = bounded(1);
        core.run.requests = tx;
        desktop_fixture(core, "audit.desktop");
        snapshot(core, &[window(40), blocking(70, 40)], &[70], &[])?;
        finish(core, 70)?;
        let press = app_press(core, "audit.desktop")?;
        core.input(press)?;
        assert!(rx.is_empty() && core.launching.is_none());
        Ok(())
    })
}

fn blocking(window_id: u32, parent: u32) -> WindowInfo {
    WindowInfo {
        modal: true,
        transient_for: Some(parent),
        ..window(window_id)
    }
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_return_skips_unconfirmed_siblings() -> Result<()> {
    with_parent(|core| {
        let windows = [window(40), window(90), window(70)];
        snapshot(core, &windows, &[90, 70], &[])?;
        finish(core, 70)?;
        snapshot(core, &windows[..2], &[], &[70])?;
        finish(core, 40)?;

        // The other application still owns its place in the map order.
        let other = WindowInfo {
            pid: 13,
            start_time: Some(72),
            ..window(50)
        };
        core.tasks.groups.insert(
            "app:other".into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: other.pid,
                start_ticks: other.start_time.unwrap(),
            }],
        );
        let windows = [window(40), window(90), other, window(70)];
        snapshot(core, &windows, &[90, 50, 70], &[])?;
        finish(core, 70)?;
        snapshot(core, &windows[..3], &[], &[70])?;
        finish(core, 50)?;
        snapshot(core, &windows[..2], &[], &[50])?;
        finish(core, 40)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_external_focus_respects_only_the_requested_modal_chain() -> Result<()> {
    with_parent(|core| {
        let mut windows = vec![window(40), blocking(70, 40), window(90)];
        core.tasks.windows = windows.clone();
        core.prune_windows();
        core.display(X::ExternalFocus { window: Some(40) })?;
        finish(core, 70)?;
        core.display(X::ExternalFocus { window: Some(90) })?;
        finish(core, 90)?;
        windows.push(blocking(80, 70));
        core.display(X::Windows(windows))?;
        core.display(X::ExternalFocus { window: Some(40) })?;
        finish(core, 80)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_last_map_cannot_bypass_a_blocking_child() -> Result<()> {
    with_parent(|core| {
        let mut windows = [window(40), blocking(70, 40), window(90)];
        snapshot(core, &windows, &[70, 40], &[])?;
        finish(core, 70)?;
        snapshot(core, &windows, &[90], &[])?;
        finish(core, 90)?;
        windows[1].modal = false;
        snapshot(core, &windows, &[70, 40], &[])?;
        finish(core, 40)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_new_blocker_at_verification_revokes_parent_focus() -> Result<()> {
    with_parent(|core| {
        let windows = vec![window(40), blocking(70, 40)];
        core.display(X::ExternalFocus { window: Some(40) })?;
        core.focus.commands();
        core.focus.phase = Phase::Verify;
        let generation = core.focus.compositor;
        core.display(X::FocusVerified {
            generation,
            windows: windows.clone(),
        })?;
        assert!(!core.focus.confirmed);
        core.display(X::Windows(windows))?;
        finish(core, 70)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_confirmation_can_replace_a_reasserted_parent() -> Result<()> {
    for verify in [false, true] {
        with_parent(|core| {
            let parent = window(40);
            let task = "app:fixture";
            core.send_close(
                crate::library::CloseRequest::Window {
                    task: task.into(),
                    life: core.tasks.life(&parent),
                    window: 40,
                    pid: parent.pid,
                    start_time: parent.start_time.unwrap(),
                },
                true,
            )?;
            let mut windows = vec![parent, blocking(117, 999)];
            snapshot(core, &windows, &[117], &[])?;
            core.display(X::ExternalFocus { window: Some(117) })?;
            assert_eq!(core.focus.target.as_ref().unwrap().base.window, 40);
            windows.push(WindowInfo {
                kind: WindowKind::Dialog,
                transient_for: Some(40),
                ..window(70)
            });
            if verify {
                // The verification inventory can get ahead of the next scan.
                core.focus.commands();
                core.focus.phase = Phase::Verify;
                core.display(X::FocusVerified {
                    generation: core.focus.compositor,
                    windows: windows.clone(),
                })?;
                assert!(!core.focus.confirmed && core.activity.closing(task));
                core.display(X::Windows(windows))?;
            } else {
                snapshot(core, &windows, &[70], &[])?;
            }
            finish(core, 70)?;
            assert!(!core.activity.closing(task));
            Ok(())
        })?;
    }
    Ok(())
}

fn enter_picker(core: &mut Core) -> Result<()> {
    core.display(X::Windows(vec![window(40), window(90)]))?;
    let base = core.focus.base().unwrap().clone();
    core.pin_switcher_origin(&base);
    let s = Scene {
        base,
        layer: Some(Layer::new(Role::Switcher, 999, false)),
    };
    present(core, s.clone());
    core.activated(s)
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_return_rechecks_the_origin_during_handoff() -> Result<()> {
    with_parent(|core| {
        enter_picker(core)?;
        core.return_from_layer()?;
        assert_eq!(core.focus.target.as_ref().unwrap().base.window, 40);
        snapshot(core, &[window(90)], &[], &[40])?;
        finish(core, 90)
    })?;
    with_parent(|core| {
        enter_picker(core)?;
        core.return_from_layer()?;
        core.focus.commands();
        core.focus.phase = Phase::Verify;
        let generation = core.focus.compositor;
        core.display(X::FocusVerified {
            generation,
            windows: vec![window(40), window(90), blocking(70, 40)],
        })?;
        finish(core, 70)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_failed_choice_keeps_the_picker_and_return_origin() -> Result<()> {
    with_parent(|core| {
        enter_picker(core)?;
        let revision = core.tasks.revision("app:fixture").unwrap();
        core.choose_window("app:fixture", revision, core.tasks.life(&window(90)))?;
        assert_eq!(core.focus.target.as_ref().unwrap().base.window, 90);
        snapshot(core, &[window(40)], &[], &[90])?;
        assert_eq!(
            core.focus.target.as_ref().and_then(Scene::switcher),
            Some(999)
        );
        let picker = core.focus.target.as_ref().unwrap().clone();
        present(core, picker.clone());
        core.activated(picker)?;
        core.return_from_layer()?;
        finish(core, 40)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_property_only_blocker_takes_focus_once() -> Result<()> {
    with_parent(|core| {
        let mut windows = vec![window(40), window(70)];
        core.display(X::Windows(windows.clone()))?;
        assert!(core.focus.target.is_none());
        windows[1] = blocking(70, 40);
        core.display(X::Windows(windows.clone()))?;
        let epoch = core.focus.epoch;
        core.display(X::Windows(windows.clone()))?;
        assert_eq!(core.focus.epoch, epoch);
        finish(core, 70)?;
        core.display(X::Windows(windows))?;
        assert_eq!(core.focus.epoch, epoch);
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_property_blockers_obey_layer_capture() -> Result<()> {
    with_parent(|core| {
        let windows = vec![window(40), blocking(70, 40)];
        core.tasks.windows = windows.clone();
        core.prune_windows();
        for layer in [Layer::keyboard(999), Layer::new(Role::Shell, 999, false)] {
            core.focus.current.as_mut().unwrap().layer = Some(layer);
            core.route_windows(None, None, None)?;
            assert!(core.focus.confirmed && core.focus.target.is_none());
        }
        core.focus.current.as_mut().unwrap().layer = None;
        core.focus.banner(999, true).unwrap();
        assert_eq!(core.focus.ack_banner(core.focus.compositor, 40), Some(true));
        core.display(X::Windows(windows))?;
        finish(core, 70)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_windows_return_leaves_the_picker_when_the_task_disappears() -> Result<()> {
    with_parent(|core| {
        enter_picker(core)?;
        core.return_from_layer()?;
        let home = core.ui.fixture_window(Role::Home, 777);
        let windows = [WindowInfo {
            app_id: Role::Home.app_id(),
            pid: home.pid,
            start_time: Some(home.start_ticks),
            ..window(777)
        }];
        core.tasks.remove("app:fixture");
        snapshot(core, &windows, &[], &[40, 90])?;
        assert_eq!(
            core.focus.target.as_ref().unwrap().owner().role,
            Some(Role::Home)
        );
        finish(core, 777)
    })
}
