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
    let base = Target::ui(host, 1, "app:layouts".into());
    core.focus.current = Some(Scene {
        base: base.clone(),
        layer: None,
    });
    core.focus.confirmed = true;
    core.focus.epoch = 7;
    core.focus.phase = focus::Phase::Idle;
    core.waiting = None;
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
    core.enter_management_page(host, View::Layout(None))?;
    press(&mut core, "layout.devices", "")?;
    press(&mut core, device, "")?;
    assert!(core.layouts.observing_device());
    assert!(core.focus.banner(2, true).is_some());
    assert_eq!(core.focus.ack_banner(core.focus.compositor, 1), Some(true));
    assert!(core.layout_observation_allowed());
    press(&mut core, "layout.test.axis.LeftX", "")?;
    assert_eq!(core.pages.permits[&host].wire.id, "layout.calibration");
    let stale = core.pages.permits[&host].wire.revision;
    let side = Scene {
        base: base.clone(),
        layer: Some(Layer::new(Role::Shell, 2, false)),
    };
    core.request_focus(side)?;
    assert!(!core.layouts.observing_device());
    assert_eq!(core.pages.permits[&host].wire.id, "layout.devices");
    core.field(host, stale, "layout.cal.neutral", String::new())?;
    core.map()?;
    assert_eq!(core.pages.view(host), Some(View::Layout(None)));
    // Complete a return to Layouts without waiting for a real compositor.
    core.focus.current = Some(Scene { base, layer: None });
    core.focus.target = None;
    core.focus.phase = focus::Phase::Idle;
    core.focus.confirmed = true;
    core.render_page(host)?;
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
    core.enter_management_page(host, View::Sensitivity)?;
    assert_eq!(core.pages.permits[&host].wire.id, "layout.speed");
    core.enter_management_page(host, View::Layout(None))?;
    assert_eq!(core.pages.permits[&host].wire.fields, editor.fields);
    press(&mut core, "layout.save", "")?;
    assert_eq!(
        core.layouts.preset(&core.db, None)?.binding(Button::South),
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
    let home = Target::ui(Role::Home, 1, "home".into());
    let confirm = |core: &mut Core, base: Target| {
        core.focus.current = Some(Scene { base, layer: None });
        core.focus.confirmed = true;
        core.focus.target = None;
        core.focus.phase = focus::Phase::Idle;
        core.waiting = None;
    };
    confirm(&mut core, home.clone());
    core.open(Role::Home, Route::Layouts)?;
    let (role, task, ..) = core.waiting.clone().context("missing cold Layouts entry")?;
    assert_eq!(role, LAYOUTS);
    assert!(core.pages.view(Role::Home).is_none());
    let host = Target::ui(role, 2, task.clone());
    confirm(&mut core, host.clone());
    core.present_management(role, &task)?;
    let global = core.pages.permits[&role].wire.revision;
    core.field(role, global, "layout.temporary_edit", String::new())?;
    let draft = core.pages.permits[&role].wire.clone();
    assert_eq!(draft.id, "layout.editor");
    confirm(&mut core, home.clone());
    core.game_action(&id, GameAction::Profile)?;
    confirm(&mut core, host.clone());
    core.present_management(role, &task)?;
    assert_eq!(core.pages.view(role), Some(View::Layout(Some(id.clone()))));
    assert_eq!(core.management_cards().count(), 1);
    core.field(role, draft.revision, "layout.save", String::new())?;
    assert_eq!(core.pages.permits[&role].wire.id, "layout.main");
    confirm(&mut core, home.clone());
    let intent = uuid::Uuid::new_v4();
    core.open_launch_layout(game.install.id, intent)?;
    confirm(&mut core, host.clone());
    core.present_management(role, &task)?;
    let chooser = core.pages.permits[&role].wire.clone();
    assert_eq!(chooser.id, "layout.launch");
    core.open_launch_layout(game.install.id, intent)?;
    assert_eq!(core.pages.permits[&role].wire.revision, chooser.revision);
    core.request_focus(Scene {
        base: home.clone(),
        layer: None,
    })?;
    confirm(&mut core, home);
    core.go(&task)?;
    confirm(&mut core, host);
    core.present_management(role, &task)?;
    let inactive = &core.pages.permits[&role].wire;
    assert_ne!(inactive.revision, chooser.revision);
    assert!(inactive.field("layout.launch").is_some_and(|f| f.disabled));
    core.field(role, inactive.revision, "layout.launch", String::new())?;
    core.field(role, chooser.revision, "layout.launch", String::new())?;
    assert!(core.layouts.needs_choice(&core.db, &id)?);
    assert!(!core.pending_launch.contains_key(&id));
    assert!(core.pages.layout_call.is_none());
    core.enter_management_page(role, View::Layout(None))?;
    let restored = &core.pages.permits[&role].wire;
    assert_eq!(restored.fields, draft.fields);
    assert_ne!(restored.revision, draft.revision);
    core.forget_page_client(role)?;
    core.enter_management_page(role, View::Layout(None))?;
    assert_eq!(core.pages.permits[&role].wire.id, "layout.main");
    Ok(())
}
