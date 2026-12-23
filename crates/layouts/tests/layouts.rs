use rusqlite::Connection;
use uuid::Uuid;
use wdeck_input::{
    Axis, AxisCalibration, Binding, Button, DeviceInfo, DeviceSelector, InputCommand, InputEvent,
    Key, OutputMode, Preset,
};
use wdeck_layouts::{
    apply_saved_calibrations, associate, copy, delete, install_schema, list, name, preset,
    preset_with_gamepad, rename, LayoutEffect, LayoutError, LayoutPatch, Layouts, DESKTOP_ID,
    GAMEPAD_ID,
};
use wdeck_protocol::Page;

fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    install_schema(&db).unwrap();
    install_schema(&db).unwrap();
    db
}

fn edit(
    layouts: &mut Layouts,
    db: &Connection,
    page: &mut Page,
    key: &str,
    value: &str,
) -> LayoutEffect {
    let effect = layouts
        .edit(db, page.revision, key, value)
        .unwrap_or_else(|error| panic!("{key}: {error}"));
    if let Some(updated) = effect.page.clone() {
        *page = updated;
    }
    effect
}

#[test]
fn editing_a_parent_updates_inherited_fields_but_not_explicit_child_disables() {
    let db = db();
    let install = Uuid::new_v4().to_string();
    let parent = copy(&db, DESKTOP_ID, "父布局", false).unwrap();
    let child = copy(&db, &parent, "子布局", false).unwrap();
    associate(&db, Some(&install), Some(&child), false).unwrap();
    let mut ui = Layouts::new(false);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.library", "");
    edit(
        &mut ui,
        &db,
        &mut page,
        &format!("layout.preset.{child}"),
        "",
    );
    edit(&mut ui, &db, &mut page, "layout.edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    assert_eq!(
        preset(&db, Some(&install)).unwrap().binding(Button::South),
        Binding::Key { key: Key::Enter }
    );
    assert!(edit(&mut ui, &db, &mut page, "layout.save", "").changed);
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(
        &mut ui,
        &db,
        &mut page,
        &format!("layout.preset.{parent}"),
        "",
    );
    edit(&mut ui, &db, &mut page, "layout.edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(
        &mut ui,
        &db,
        &mut page,
        "layout.binding.keys",
        "Ctrl+Shift+S",
    );
    edit(&mut ui, &db, &mut page, "layout.button.East", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Space");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let resolved = preset(&db, Some(&install)).unwrap();
    assert_eq!(resolved.binding(Button::South), Binding::Disabled);
    assert_eq!(
        resolved.binding(Button::East),
        Binding::Key { key: Key::Space }
    );
    assert_eq!(resolved.binding(Button::Home), Binding::Disabled);
    assert_eq!(name(&db, Some(&install)).unwrap(), "子布局");
    assert_eq!(delete(&db, &parent), Err(LayoutError::InUse));
    assert_eq!(delete(&db, &child), Err(LayoutError::InUse));
    associate(&db, Some(&install), None, false).unwrap();
    delete(&db, &child).unwrap();
    delete(&db, &parent).unwrap();
}

#[test]
fn temporary_overrides_are_scoped_and_can_be_cleared_without_touching_sqlite() {
    let db = db();
    let id = Uuid::new_v4().to_string();
    let other = Uuid::new_v4().to_string();
    let mut ui = Layouts::new(false);
    let mut page = ui.open(&db, Some(&id)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.owner_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let stale = page.revision;
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    assert!(matches!(
        ui.edit(&db, stale, "layout.save", ""),
        Err(LayoutError::Changed)
    ));
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Ctrl+S");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert_eq!(
        ui.preset(&db, Some(&id)).unwrap().binding(Button::South),
        Binding::Chord {
            keys: vec![Key::Control, Key::S]
        }
    );
    assert_eq!(
        preset(&db, Some(&id)).unwrap().binding(Button::South),
        Binding::Disabled
    );
    assert_eq!(
        ui.preset(&db, Some(&other)).unwrap().binding(Button::South),
        Binding::Key { key: Key::Enter }
    );
    assert!(ui.clear_temporary(Some(&id)).unwrap());
    assert_eq!(
        ui.preset(&db, Some(&id)).unwrap().binding(Button::South),
        Binding::Disabled
    );
}

#[test]
fn layout_names_default_associations_and_gamepad_permissions_are_protected() {
    let db = db();
    let custom = copy(&db, DESKTOP_ID, "Custom", false).unwrap();
    assert_eq!(
        copy(&db, DESKTOP_ID, "custom", false),
        Err(LayoutError::DuplicateName)
    );
    assert_eq!(
        rename(&db, DESKTOP_ID, "System"),
        Err(LayoutError::ReadOnly)
    );
    assert_eq!(
        associate(&db, Some("not-uuid"), Some(&custom), false),
        Err(LayoutError::InvalidOwner)
    );
    assert_eq!(
        associate(&db, None, Some(GAMEPAD_ID), false),
        Err(LayoutError::GamepadUnavailable)
    );
    assert_eq!(
        copy(&db, GAMEPAD_ID, "Pad", false),
        Err(LayoutError::GamepadUnavailable)
    );
    assert_eq!(list(&db, false).unwrap().len(), 2);
    let pad = copy(&db, GAMEPAD_ID, "Custom Pad", true).unwrap();
    associate(&db, None, Some(&pad), true).unwrap();
    assert_eq!(preset(&db, None).unwrap().mode, OutputMode::KeyboardMouse);
    assert_eq!(
        preset_with_gamepad(&db, None, true).unwrap(),
        Preset::gamepad()
    );
    assert_eq!(delete(&db, &pad), Err(LayoutError::InUse));
    let mut impossible = LayoutPatch::default();
    impossible
        .bindings
        .insert(Button::QuickAccess, Binding::Key { key: Key::Escape });
    assert_eq!(
        impossible.apply(Preset::desktop()),
        Err(LayoutError::InvalidBinding)
    );
}

#[test]
fn test_subscription_live_events_and_calibration_teardown_are_scoped_to_the_device() {
    exercise_calibration("/dev/input/by-id/usb-fixture");
}

#[test]
fn inputplumber_calibration_survives_event_node_changes() {
    exercise_calibration("inputplumber:xb360");
}

fn exercise_calibration(path: &str) {
    let db = db();
    let mut ui = Layouts::default();
    let info = DeviceInfo {
        id: 22,
        name: "Fixture pad".into(),
        path: path.into(),
        buttons: vec![Button::South, Button::LeftTrigger, Button::QuickAccess],
        axes: vec![Axis::LeftX, Axis::LeftTrigger],
    };
    ui.event(&db, &InputEvent::DeviceAdded(info.clone()))
        .unwrap();
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.devices", "");
    let observer = edit(&mut ui, &db, &mut page, "layout.device.22", "");
    assert!(matches!(
        observer.commands.as_slice(),
        [InputCommand::ObserveDevice(Some(22))]
    ));
    let changed = ui
        .event(
            &db,
            &InputEvent::PhysicalButton {
                device: 22,
                button: Button::South,
                pressed: true,
            },
        )
        .unwrap()
        .page
        .unwrap();
    assert_eq!(changed.revision, page.revision);
    assert_eq!(
        changed
            .fields
            .iter()
            .find(|field| field.key == "layout.test.button.South")
            .unwrap()
            .value,
        "按下"
    );
    let update = |ui: &mut Layouts, raw| {
        ui.event(
            &db,
            &InputEvent::PhysicalAxis {
                device: 22,
                axis: Axis::LeftX,
                raw,
                normalized: 0.0,
            },
        )
        .unwrap()
    };
    update(&mut ui, 30);
    edit(&mut ui, &db, &mut page, "layout.test.axis.LeftX", "");
    edit(&mut ui, &db, &mut page, "layout.cal.neutral", "");
    update(&mut ui, -920);
    let calibrated = update(&mut ui, 1050).page.unwrap();
    assert!(
        !calibrated
            .fields
            .iter()
            .find(|field| field.key == "layout.cal.apply")
            .unwrap()
            .disabled
    );
    page = calibrated;
    let effect = edit(&mut ui, &db, &mut page, "layout.cal.apply", "");
    let [InputCommand::ObserveDevice(None), InputCommand::SetCalibration {
        device,
        axis,
        calibration,
    }] = effect.commands.as_slice()
    else {
        panic!("incorrect calibration commands")
    };
    assert_eq!((*device, *axis), (22, Axis::LeftX));
    assert_eq!(
        *calibration,
        AxisCalibration {
            minimum: -920,
            center: 30,
            maximum: 1050,
            invert: false
        }
    );
    let mut devices = [DeviceSelector {
        name: info.name,
        path: Some(info.path),
        ..DeviceSelector::default()
    }];
    apply_saved_calibrations(&db, &mut devices).unwrap();
    assert_eq!(devices[0].calibration[&Axis::LeftX], *calibration);
    edit(&mut ui, &db, &mut page, "layout.device.22", "");
    let removed = ui
        .event(&db, &InputEvent::DeviceRemoved { device: 22 })
        .unwrap();
    assert!(matches!(
        removed.commands.as_slice(),
        [InputCommand::ObserveDevice(None)]
    ));
    assert_eq!(removed.page.unwrap().id, "layout.devices");
}
