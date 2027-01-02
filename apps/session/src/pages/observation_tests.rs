//! Session owns the authorization decision even if an old worker sample is queued.
use super::*;
use crate::focus::{Layer, Scene, Target};
use wdeck_input::{Axis, Button, DeviceInfo, DeviceSample, Observation};

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_retires_observation_before_focus_handoff_without_losing_the_draft() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let host = LAYOUTS;
    present_actor(&mut core, Role::Home)?;
    core.input(InputEvent::DeviceAdded(DeviceInfo {
        id: 22,
        name: "Fixture".into(),
        path: "inputplumber:xb360".into(),
        buttons: vec![Button::South],
        axes: vec![Axis::LeftX],
    }))?;
    let press = |core: &mut Core, key: &str, value: &str| {
        let revision = core.pages.permits[&host].wire.revision;
        core.field(host, revision, key, value.into())
    };
    let device = "layout.device.22";
    let id = super::disk_tests::publish(&mut core)?.id();
    core.open_layout(Some(id.clone()))?;
    let task = present_actor(&mut core, host)?;
    assert_eq!(core.pages.management_task(host), Some(task.as_str()));
    let base = core.focus.active().context("committed Layouts target")?;
    press(&mut core, "layout.devices", "")?;
    press(&mut core, device, "")?;
    assert!(core.layouts.observing_device());
    assert!(core.focus.banner(2, true).is_some());
    assert_eq!(
        core.focus.ack_banner(core.focus.compositor, base.window),
        Some(true)
    );
    assert!(core.layout_observation_allowed());
    press(&mut core, "layout.test.axis.LeftX", "")?;
    assert_eq!(core.pages.permits[&host].wire.id, "layout.calibration");
    let stale = core.pages.permits[&host].wire.revision;
    let side = Scene {
        base,
        layer: Some(Layer::new(Role::Shell, 2, false)),
    };
    core.request_focus(side)?;
    assert!(!core.layouts.observing_device());
    assert_eq!(core.pages.permits[&host].wire.id, "layout.devices");
    core.field(host, stale, "layout.cal.neutral", String::new())?;
    core.map()?;
    assert_eq!(core.pages.view(host), Some(View::Layout(Some(id.clone()))));
    core.go(&task)?;
    assert_eq!(present_actor(&mut core, host)?, task);
    assert_eq!(core.pages.permits[&host].wire.id, "layout.devices");
    assert!(!core.layouts.observing_device());
    press(&mut core, device, "")?;
    assert!(core.layouts.observing_device());
    core.control.idle.begin_explicit_sleep();
    core.input(InputEvent::Observed {
        observation: Observation {
            device: 22,
            generation: 1,
        },
        sample: DeviceSample::Axis {
            axis: Axis::LeftX,
            raw: 999,
            normalized: 1.0,
        },
    })?;
    assert!(!core.layouts.observing_device());
    core.control.idle.finish_explicit_sleep(false);
    press(&mut core, device, "")?;
    assert!(core.layouts.observing_device());
    core.editor_target(host, 8, true)?;
    assert!(!core.layouts.observing_device());
    core.editor_target(host, 0, false)?;
    core.back(host)?;
    press(&mut core, "layout.temporary_edit", "")?;
    press(&mut core, "layout.button.South", "")?;
    press(&mut core, "layout.binding.keys", "Tab")?;
    let editor = core.pages.permits[&host].wire.clone();
    assert!(core
        .layouts
        .retained_page(Some("other-installation"), false)
        .is_none());
    assert!(core.layouts.retained_page(None, true).is_none());
    assert_eq!(editor.id, "layout.editor");
    core.open_layout(None)?;
    assert_eq!(present_actor(&mut core, host)?, task);
    assert_eq!(core.pages.permits[&host].wire.id, "layout.library");
    core.open_layout(Some(id.clone()))?;
    assert_eq!(present_actor(&mut core, host)?, task);
    assert_eq!(core.pages.permits[&host].wire.fields, editor.fields);
    press(&mut core, "layout.save", "")?;
    assert_eq!(
        core.layouts
            .preset(&core.db, Some(&id))?
            .binding(Button::South),
        wdeck_input::Binding::Key {
            key: wdeck_input::Key::Tab
        }
    );
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_layout_cold_entry_hot_switch_and_abandoned_launch() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let game = super::disk_tests::publish(&mut core)?;
    let id = game.id();
    let activate = |core: &mut Core| {
        let scene = core
            .focus
            .current
            .clone()
            .context("committed application")?;
        core.activated(scene)
    };
    present_actor(&mut core, Role::Home)?;
    let home = core.focus.current.clone().context("startup Home")?;
    core.open(Role::Home, Route::Layouts)?;
    assert!(core.pages.view(Role::Home).is_none());
    let role = LAYOUTS;
    let task = present_actor(&mut core, role)?;
    assert_eq!(core.pages.management_task(role), Some(task.as_str()));
    let global = core.pages.permits[&role].wire.revision;
    core.field(role, global, "layout.preset.desktop", String::new())?;
    let draft = core.pages.permits[&role].wire.clone();
    assert_eq!(draft.id, "layout.editor");
    core.go("home")?;
    present_actor(&mut core, Role::Home)?;
    core.game_action(&id, GameAction::Profile)?;
    assert_eq!(present_actor(&mut core, role)?, task);
    assert_eq!(core.pages.view(role), Some(View::Layout(Some(id.clone()))));
    assert_eq!(core.management_cards().count(), 1);
    core.field(role, draft.revision, "layout.save", String::new())?;
    assert_eq!(core.pages.permits[&role].wire.id, "layout.main");
    core.go("home")?;
    present_actor(&mut core, Role::Home)?;
    assert!(core
        .open_launch_layout(game.install.id, uuid::Uuid::new_v4())
        .is_err());
    core.game_action(&id, GameAction::Play)?;
    let intent = core
        .monitor
        .launch_intent
        .as_ref()
        .context("planned Play")?
        .id;
    let cold_epoch = core.focus.epoch;
    core.open_launch_layout(game.install.id, intent)?;
    assert_eq!(core.focus.epoch, cold_epoch);
    assert_eq!(present_actor(&mut core, role)?, task);
    let chooser = core.pages.permits[&role].wire.clone();
    assert_eq!(chooser.id, "layout.launch");
    // Committing the page alone does not arm the launch. The matching
    // foreground activation must still accept this exact task and epoch.
    core.field(role, chooser.revision, "layout.launch", String::new())?;
    assert!(core.layouts.needs_choice(&core.db, &id)?);
    activate(&mut core)?;
    core.open_launch_layout(game.install.id, intent)?;
    assert_eq!(core.pages.permits[&role].wire.revision, chooser.revision);
    core.request_focus(home)?;
    assert!(core.monitor.launch_intent.is_none());
    // Even reversing the handoff before Home commits must not revive Play.
    core.go(&task)?;
    assert_eq!(present_actor(&mut core, role)?, task);
    let inactive = &core.pages.permits[&role].wire;
    assert_ne!(inactive.revision, chooser.revision);
    assert!(inactive.field("layout.launch").is_some_and(|f| f.disabled));
    core.field(role, inactive.revision, "layout.launch", String::new())?;
    core.field(role, chooser.revision, "layout.launch", String::new())?;
    assert!(core.layouts.needs_choice(&core.db, &id)?);
    assert!(!core.pending_launch.contains_key(&id));
    assert!(core.monitor.launch_intent.is_none());
    core.go("home")?;
    present_actor(&mut core, Role::Home)?;
    core.game_action(&id, GameAction::Play)?;
    let next = core.monitor.launch_intent.as_ref().context("new Play")?.id;
    assert_ne!(next, intent);
    assert_eq!(present_actor(&mut core, role)?, task);
    activate(&mut core)?;
    let revision = core.pages.permits[&role].wire.revision;
    core.finish_launch_layout(game.install.id, intent, true)?;
    core.field(role, chooser.revision, "layout.launch", String::new())?;
    assert!(core.layouts.needs_choice(&core.db, &id)?);
    assert_eq!(
        core.monitor.launch_intent.as_ref().map(|call| call.id),
        Some(next)
    );
    core.back(role)?;
    assert!(core.monitor.launch_intent.is_none());
    assert!(core.layouts.needs_choice(&core.db, &id)?);
    assert!(core
        .waiting
        .as_ref()
        .is_some_and(|(target, ..)| *target == Role::Home));
    present_actor(&mut core, Role::Home)?;
    core.game_action(&id, GameAction::Play)?;
    assert_eq!(present_actor(&mut core, role)?, task);
    activate(&mut core)?;
    let confirmed = core.pages.permits[&role].wire.revision;
    assert_ne!(confirmed, revision);
    core.field(role, confirmed, "layout.launch", String::new())?;
    assert!(!core.layouts.needs_choice(&core.db, &id)?);
    assert!(!core.pending_launch.contains_key(&id));
    let resume = core
        .monitor
        .launch_intent
        .as_ref()
        .context("planned Home")?
        .id;
    core.finish_launch_layout(game.install.id, resume, true)?;
    assert_eq!(
        core.monitor.launch_intent.as_ref().map(|call| call.id),
        Some(resume)
    );
    // A new user request for Home cannot impersonate the pending handoff.
    core.go("home")?;
    present_actor(&mut core, Role::Home)?;
    activate(&mut core)?;
    assert!(core.monitor.launch_intent.is_none());
    assert!(!core.pending_launch.contains_key(&id));
    core.open(Role::Home, Route::Layouts)?;
    assert_eq!(present_actor(&mut core, role)?, task);
    let restored = &core.pages.permits[&role].wire;
    assert_eq!(restored.fields, draft.fields);
    assert_ne!(restored.revision, draft.revision);
    core.go("home")?;
    present_actor(&mut core, Role::Home)?;
    core.lost_management(role)?;
    assert!(core.management.role(&task).is_none());
    assert!(core.pages.management_task(role).is_none());
    core.open(Role::Home, Route::Layouts)?;
    assert_ne!(present_actor(&mut core, role)?, task);
    assert_eq!(core.pages.permits[&role].wire.id, "layout.library");
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn sidebar_actor_launch_dispatches_once_after_the_planned_home_commit() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let (sender, requests) = crossbeam_channel::unbounded();
    core.run.requests = sender;
    let record = super::disk_tests::publish(&mut core)?;
    let id = record.id();
    let home = Scene {
        base: Target::ui(Role::Home, 1, "home".into()),
        layer: None,
    };
    core.focus.current = Some(home.clone());
    core.focus.confirmed = true;
    core.game_action(&id, GameAction::Play)?;
    let role = LAYOUTS;
    let task = present_actor(&mut core, role)?;
    let committed = core.focus.current.clone().context("layout commit")?;
    assert_eq!(committed.base.task, task);
    core.activated(committed)?;
    let revision = core.pages.permits[&role].wire.revision;
    core.field(role, revision, "layout.launch", String::new())?;
    core.field(role, revision, "layout.launch", String::new())?;
    assert!(!core.layouts.needs_choice(&core.db, &id)?);
    assert!(requests.is_empty());
    let (role, task, ..) = core.waiting.take().context("planned Home return")?;
    assert_eq!((role, task.as_str()), (Role::Home, "home"));
    core.focus.target = Some(home.clone());
    core.focus.phase = focus::Phase::Present;
    core.launch_window_focused()?;
    assert!(requests.is_empty());
    core.focus.phase = focus::Phase::Verify;
    let generation = core.focus.compositor;
    let committed = core.focus.commit(generation).context("Home commit")?;
    core.activated(committed)?;
    assert!(
        matches!(requests.try_recv(), Ok(crate::run::Start::Game(game, ..))
        if game.install.id == record.install.id)
    );
    assert!(core.monitor.launch_intent.is_none());
    assert!(core.pending_launch.contains_key(&id));
    core.launch_window_focused()?;
    core.game_action(&id, GameAction::Play)?;
    assert!(requests.is_empty());
    Ok(())
}
