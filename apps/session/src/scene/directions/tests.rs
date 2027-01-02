use super::*;
use wdeck_input::{DeviceInfo, DeviceSample, PhysicalEvent, SystemKeys};

pub(crate) fn pair(
    core: &mut Core,
    worker: &wdeck_input::InputWorker,
    physical: &std::sync::mpsc::Sender<PhysicalEvent>,
) -> Result<()> {
    let generation = core.focus.epoch;
    let target = core.focus.base().unwrap().clone();
    let receive = || worker.events.recv_timeout(Duration::from_secs(3)).unwrap();
    for (id, path) in [(1, "inputplumber:xb360"), (2, "inputplumber:keyboard")] {
        physical
            .send(PhysicalEvent::Connect {
                info: DeviceInfo {
                    id,
                    path: path.into(),
                    name: "fixture".into(),
                    buttons: Button::ALL.to_vec(),
                    axes: vec![],
                },
                held: vec![],
                axes: [0.; 6],
            })
            .unwrap();
        let device = receive();
        assert!(matches!(device, InputEvent::DeviceAdded(_)));
        core.input(device)?;
        core.monitor.controller_nodes.insert(path.into(), id);
    }
    worker
        .send(Input::BeginFocus {
            generation,
            seat_sequence: None,
        })
        .unwrap();
    assert!(matches!(receive(), InputEvent::Stopped { .. }));
    worker
        .send(
            core.monitor
                .pad_routes
                .publish(generation, target.role, None),
        )
        .unwrap();
    worker
        .send(Input::ConfirmFocus {
            generation,
            seat_sequence: None,
            target: ReceiverTarget::Ui {
                window: target.window,
            },
            preset: wdeck_layouts::system_shortcuts(&core.db)?,
            keyboard_capture: None,
        })
        .unwrap();
    for _ in 0..2 {
        match receive() {
            InputEvent::FocusReady { .. } => {}
            receipt @ InputEvent::RoutesReady { .. } => core.input(receipt)?,
            event => panic!("unexpected receipt {event:?}"),
        }
    }

    Ok(())
}

#[test]
fn grant_and_hint_share_dense_indices_when_capabilities_change() {
    let mut state = Directions::default();
    state
        .configure(
            2,
            wdeck_layouts::default_directions(),
            &mut Targets::default(),
        )
        .unwrap();
    let game = Grant {
        generation: 2,
        keyboard: 7,
        pad: 8,
        request: Some(4),
        available: 0b111111,
        returning: 0,
    };
    let table = game.table(&state.rows);
    assert!(table.validate().is_ok());
    assert_eq!(table.entries.len(), 6);
    assert!(table.entries[2].keyboard);
    let matched = game.hint(&state.rows, 2, 0b11, false);
    assert_eq!(matched.rows.len(), 2);
    assert_eq!(matched.rows[1].title, "上一个应用");
    let home = Grant {
        available: 0b010101,
        request: None,
        ..game
    };
    assert!(home.table(&state.rows).validate().is_ok());
    assert_eq!(home.table(&state.rows).entries.len(), 3);
    assert!(home.table(&state.rows).entries[1].keyboard);
    assert_eq!(home.hint(&state.rows, 1, 4, false).rows[0].title, "免打扰");
    assert!(state.publish(2, Some(game)).is_some());
    state.showing = Some(9);
    assert!(!state.finish(8));
    assert!(state.publish(2, Some(game)).is_none());
    assert_eq!(state.showing, Some(9));
    assert!(state.finish(9));
    assert!(!state.finish(9));
    assert!(state.publish(2, Some(home)).is_some());
    assert!(state.publish(3, None).is_some());
    assert!(state.publish(3, None).is_none());
}

#[test]
fn direction_apps_reuse_shortcut_indices_and_refresh_only_bound_titles() -> Result<()> {
    let version = 5;
    let mut targets = Targets::default();
    let mut preset = Preset::desktop();
    let binding = Binding::SwitchApplication {
        id: "11999.desktop".into(),
    };
    preset.fn_bindings.insert(Button::Down, binding.clone());
    targets.compile(&mut preset, version)?;
    let mut state = Directions::default();
    state.configure(
        version,
        vec![
            DirectionBinding {
                sequence: vec![Button::Up; 2],
                binding,
            },
            DirectionBinding {
                sequence: vec![Button::Down; 6],
                binding: Binding::SwitchApplication {
                    id: STEAM_APP_ID.into(),
                },
            },
        ],
        &mut targets,
    )?;
    assert_eq!(
        preset.fn_bindings[&Button::Down],
        Binding::System {
            action: state.rows[0].action
        }
    );
    let apps = (0..12_000)
        .map(|i| wdeck_browse::DesktopApp {
            id: format!("{i}.desktop"),
            title: format!("Demo {i}"),
            icon: String::new(),
            comment: String::new(),
            path: Default::default(),
        })
        .collect::<Vec<_>>();
    state.refresh_catalog(&apps, true);
    let grant = Grant {
        generation: version,
        keyboard: 3,
        pad: 4,
        request: None,
        available: 3,
        returning: 0,
    };
    let hint = grant.hint(&state.rows, 0, 3, false);
    assert_eq!(hint.rows[0].title, "Demo 11999");
    assert_eq!(hint.rows[1].title, "Steam");
    assert_eq!(hint.rows[1].steps.len(), 6);
    state.refresh_catalog(&[], false);
    let grant = Grant {
        available: 2,
        returning: 2,
        ..grant
    };
    assert_eq!(
        grant.hint(&state.rows, 0, 1, false).rows[0].title,
        "返回上一应用"
    );
    let grant = Grant {
        available: 0,
        returning: 0,
        ..grant
    };
    assert!(
        matches!(state.publish(version,Some(grant)),Some(Input::SetDirections{table:Some(rows),..}) if rows.entries.is_empty())
    );
    state.configure(version + 1, vec![], &mut targets)?;
    assert!(state.enabled.is_none());
    assert!(matches!(
        state.publish(version + 1, None),
        Some(Input::SetDirections { table: None, .. })
    ));
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home and Shell"]
fn frame_actor_directions_complete_without_a_display_and_reject_a_stale_grant() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(temp.path())?, false, tx, updates)?;
    pages::present_actor(&mut core, Role::Home)?;
    core.layouts = wdeck_layouts::Layouts::default().with_device(DeviceKind::PocketDs);
    core.managed = true;
    core.monitor.sequence = 1;
    let home = core.focus.base().unwrap().clone();
    let identity = core.ui.fixture_window(Role::Home, home.window);
    core.tasks.windows.push(WindowInfo {
        window: home.window,
        app_id: home.app_id,
        pid: identity.pid,
        start_time: Some(identity.start_ticks),
        ..tasks::tests::window()
    });
    core.focus.retire_input();
    let generation = core.focus.epoch;
    core.focus.target = core.focus.current.clone();
    core.focus.phase = Phase::Verify;
    core.focus.commit(core.focus.compositor).unwrap();
    let (worker, physical, _output) = wdeck_input::spawn_simulated_with_keys(SystemKeys::PocketDs)?;
    pair(&mut core, &worker, &physical)?;
    let receive = || worker.events.recv_timeout(Duration::from_secs(3)).unwrap();
    let mut layout = RuntimeLayout {
        source: LayoutSource::Fallback,
        preset: wdeck_layouts::system_shortcuts(&core.db)?,
        directions: wdeck_layouts::default_directions(),
    };
    core.apps.push(wdeck_browse::DesktopApp {
        id: "demo.desktop".into(),
        title: "Demo".into(),
        icon: String::new(),
        comment: String::new(),
        path: Default::default(),
    });
    layout.directions.insert(
        0,
        DirectionBinding {
            sequence: vec![Button::Right, Button::Left, Button::Up],
            binding: Binding::SwitchApplication {
                id: "demo.desktop".into(),
            },
        },
    );
    core.compile_shortcuts(&mut layout, generation)?;
    // Send the production snapshot to a simulated worker. The original
    // X11 input thread remains owned by Services for orderly shutdown.
    let original = std::mem::replace(&mut core.services.input, worker.commands.clone());
    core.sync_directions()?;
    assert!(core.monitor.directions.grant.is_some());
    let press = |device, button, pressed| {
        physical
            .send(PhysicalEvent::Timed {
                device,
                at: Instant::now(),
                sample: DeviceSample::Button { button, pressed },
            })
            .unwrap()
    };
    let gesture = |steps: [Button; 3]| {
        press(2, Button::BackRight, true);
        let shown = receive();
        assert!(
            matches!(shown, InputEvent::DirectionProgress { visible: true, .. }),
            "{shown:?}"
        );
        for button in steps {
            press(1, button, true);
            press(1, button, false);
        }
        press(2, Button::BackRight, false);
        let completed = loop {
            match receive() {
                event @ InputEvent::DirectionComplete { .. } => break event,
                InputEvent::DirectionProgress { visible: true, .. } => {}
                event => panic!("unexpected input {event:?}"),
            }
        };
        assert!(matches!(
            receive(),
            InputEvent::DirectionProgress { visible: false, .. }
        ));
        (shown, completed)
    };
    let quiet = || gesture([Button::Down, Button::Left, Button::Up]);
    let before = core.theme.quiet;
    let (late, fast) = quiet();
    core.input(fast.clone())?;
    core.sync_directions()?;
    assert_ne!(core.theme.quiet, before);
    core.input(fast)?;
    core.input(late)?;
    assert_ne!(core.theme.quiet, before);
    assert!(core.monitor.directions.showing.is_none());
    let keyboard = || gesture([Button::Up, Button::Left, Button::Up]);
    let bin = std::mem::replace(&mut core.paths.bin, temp.path().join("missing"));
    let (_, failed) = keyboard();
    core.input(failed)?;
    assert!(!core.control.keyboard.holds_surface());
    let ready = receive();
    assert!(matches!(ready, InputEvent::RoutesReady { .. }), "{ready:?}");
    core.input(ready)?;
    core.sync_directions()?;
    core.paths.bin = bin;

    // Direction actions share the ordinary binding's stable application index.
    // A disappeared entry shifts dense positions, not application identities.
    let app = |id: &str| wdeck_browse::DesktopApp {
        id: id.into(),
        title: format!("Title {id}"),
        icon: String::new(),
        comment: String::new(),
        path: Default::default(),
    };
    let (tx, launches) = crossbeam_channel::bounded(1);
    core.run.requests = tx;
    let launch = || gesture([Button::Right, Button::Left, Button::Up]);
    let (progress, expired) = launch();
    core.input(progress)?;
    assert!(core.monitor.directions.showing.is_some());
    core.apps = vec![app("other.desktop")];
    core.monitor.directions.refresh_catalog(&core.apps, false);
    core.sync_directions()?;
    assert!(core.monitor.directions.showing.is_none());
    assert!(launches.is_empty());
    core.apps.push(app("demo.desktop"));
    core.monitor.directions.refresh_catalog(&core.apps, false);
    core.sync_directions()?;
    core.input(expired)?;
    assert!(launches.is_empty());
    let (_, accepted) = launch();
    let version = core.monitor.directions.version;
    core.apps.reverse();
    core.monitor.directions.refresh_catalog(&core.apps, false);
    core.sync_directions()?;
    assert_eq!(core.monitor.directions.version, version);
    core.input(accepted.clone())?;
    assert!(
        matches!(launches.try_recv(),Ok(run::Start::Desktop(app,_,None)) if app.id=="demo.desktop")
    );
    core.input(accepted)?;
    assert!(launches.is_empty());
    core.cancel_shortcut_launch();
    core.launch_focused("app:demo.desktop");
    core.sync_directions()?;

    let (progress, stale) = quiet();
    core.input(progress)?;
    core.sync_directions()?;
    assert!(core.monitor.directions.showing.is_some());
    assert!(core.overlays.needed());
    core.push(Role::Home, pages::View::Power)?;
    core.sync_directions()?;
    assert!(core.monitor.directions.grant.is_none());
    assert!(core.monitor.directions.showing.is_none());
    assert!(!core.overlays.needed());
    core.input(stale.clone())?;
    core.back(Role::Home)?;
    core.sync_directions()?;
    assert!(core.monitor.directions.grant.is_some());
    core.input(stale)?;
    assert_ne!(core.theme.quiet, before);
    // A delayed action cannot survive a paired source loss, even if
    // the next report has the same dense indices.
    let (_, stale) = quiet();
    core.monitor
        .controller_nodes
        .remove("inputplumber:keyboard");
    core.sync_directions()?;
    core.monitor
        .controller_nodes
        .insert("inputplumber:keyboard".into(), 2);
    core.sync_directions()?;
    core.input(stale)?;
    assert_ne!(core.theme.quiet, before);
    let (_, request) = keyboard();
    assert!(matches!(
        request,
        InputEvent::DirectionComplete { keyboard: true, .. }
    ));
    core.input(request.clone())?;
    assert!(core.control.keyboard.holds_surface());
    core.sync_directions()?;
    assert!(core.monitor.directions.grant.is_none());
    core.input(request)?;
    assert!(core.control.keyboard.holds_surface());
    core.services.input = original;
    worker.send(Input::Shutdown).unwrap();
    worker.thread.join().unwrap();
    Ok(())
}
