use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use uuid::Uuid;
use wdeck_input::{
    spawn_simulated, Axis, AxisCalibration, Binding, Button, DeviceInfo, DeviceSample,
    DeviceSelector, InputCommand, InputEvent, Key, MouseButton, Navigation, Observation,
    OutputButton, OutputEvent, OutputMode, PhysicalEvent, Preset, StickConfig, StickMode,
    SystemAction, Target,
};
use wdeck_layouts::{
    apply_saved_calibrations, associate, copy, delete, install_schema, list, name, preset,
    preset_with_gamepad, rename, Direction, LayoutEffect, LayoutError, LayoutPatch, Layouts,
    DESKTOP_ID, GAMEPAD_ID,
};
use wdeck_protocol::{Control, DeviceKind, Field, MapItem, Nav, Page, Style};

fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    install_schema(&db).unwrap();
    install_schema(&db).unwrap();
    db
}

fn expected_xbox(db: &Connection) -> Preset {
    Preset {
        fn_bindings: wdeck_layouts::system_shortcuts(db).unwrap().fn_bindings,
        ..Preset::mapped_xbox()
    }
}

#[test]
fn desktop_uses_the_same_mouse_speed_for_both_sticks() {
    let layout = preset(&db(), None).unwrap();
    for stick in [layout.left_stick, layout.right_stick] {
        assert_eq!(stick.mode, StickMode::Mouse);
        assert_eq!(stick.speed, 1000.0);
    }
}

const SCREENSHOT: &str = "截图";
const SCREENSHOT_KEY: &str = "layout.binding.system.Screenshot";

#[test]
fn chassis_default_is_visible_on_both_layers_but_only_an_explicit_binding_persists() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let id = copy(&db, DESKTOP_ID, "Screenshot", false).unwrap();
    let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
    let patch = || {
        db.query_row(
            "SELECT patch FROM wdeck_layout_presets WHERE id=?1",
            [&id],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    let old = patch();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.effective", "");
    let extra = field(&page, "layout.effective.Extra");
    assert_eq!(extra.value, SCREENSHOT);
    assert_eq!(extra.detail, "机身默认");
    page = ui.open(&db, None).unwrap().page.unwrap();
    assert_eq!(preview(&page, &id, "layout.button.Extra").value, SCREENSHOT);
    edit(&mut ui, &db, &mut page, &format!("layout.preset.{id}"), "");
    assert_eq!(field(&page, "layout.button.Extra").value, SCREENSHOT);
    assert_eq!(map_item(&page, "layout.button.Extra").other, SCREENSHOT);
    for key in ["layout.button.Extra", "layout.binding.disable"] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    let reset = map_item(&page, "layout.button.Extra").reset.clone();
    edit(&mut ui, &db, &mut page, &reset, "");
    assert!(page.note.contains(SCREENSHOT));
    edit(&mut ui, &db, &mut page, "layout.reset.confirm", "");
    assert_eq!(field(&page, "layout.button.Extra").value, SCREENSHOT);
    assert_eq!(patch(), old);
    for key in ["layout.button.Extra", "layout.binding.tab.system"] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    assert_eq!(field(&page, SCREENSHOT_KEY).label, SCREENSHOT);
    assert_eq!(field(&page, SCREENSHOT_KEY).value, "selected");
    edit(&mut ui, &db, &mut page, SCREENSHOT_KEY, "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let stored = patch();
    assert!(stored.contains(r#""action":"screenshot""#));
    let decoded: LayoutPatch = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        decoded.bindings[&Button::Extra],
        Binding::System {
            action: SystemAction::Screenshot
        }
    );
    for key in [
        &format!("layout.preset.{id}"),
        "layout.button.Extra",
        "layout.binding.inherit",
        "layout.save",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    // Removing the action with the new editor restores the old patch format.
    assert!(!patch().contains("screenshot"));
    assert_eq!(
        serde_json::from_str::<LayoutPatch>(&patch()).unwrap(),
        serde_json::from_str::<LayoutPatch>(&old).unwrap()
    );
}

#[test]
fn inherited_extra_follows_the_child_modifier_in_hints_reset_and_saved_layout() {
    let db = db();
    let parent = copy(&db, DESKTOP_ID, "Parent", false).unwrap();
    let child = copy(&db, &parent, "Child", false).unwrap();
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id=?2",
        [&parent, &child],
    )
    .unwrap();
    db.execute(
        "UPDATE wdeck_layout_presets SET patch=?2 WHERE id=?1",
        [&parent, r#"{"fn_button":"extra"}"#],
    )
    .unwrap();
    let owner = Uuid::new_v4().to_string();
    associate(&db, Some(&owner), Some(&child), false).unwrap();
    let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    for key in [&format!("layout.preset.{child}"), "layout.button.Extra"] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    choose(&mut ui, &db, &mut page, "layout.fn.source", "LC");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    for reset in [false, true] {
        assert_eq!(field(&page, "layout.button.Extra").value, SCREENSHOT);
        edit(&mut ui, &db, &mut page, "layout.button.Extra", "");
        edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
        assert_eq!(
            field(&page, "layout.button.Extra").detail,
            format!("已覆盖 · 继承值 {SCREENSHOT}")
        );
        if reset {
            edit(&mut ui, &db, &mut page, "layout.reset.Extra", "");
            assert_eq!(page.note, format!("当前：Tab\n默认：{SCREENSHOT}"));
            edit(&mut ui, &db, &mut page, "layout.reset.confirm", "");
        } else {
            edit(&mut ui, &db, &mut page, "layout.button.Extra", "");
            assert_eq!(
                field(&page, "layout.binding.inherit").label,
                format!("继承 {SCREENSHOT}")
            );
            edit(&mut ui, &db, &mut page, "layout.binding.inherit", "");
        }
        assert_eq!(field(&page, "layout.button.Extra").value, SCREENSHOT);
        edit(&mut ui, &db, &mut page, "layout.save", "");
        let saved = ui.preset(&db, Some(&owner)).unwrap();
        assert_eq!(saved.fn_button, Some(Button::BackLeft));
        assert!(!saved.bindings.contains_key(&Button::Extra));
        assert_eq!(
            ui.system_keys()
                .default_action(Button::Extra, Some((&saved, false))),
            Some(SystemAction::Screenshot)
        );
        edit(
            &mut ui,
            &db,
            &mut page,
            &format!("layout.preset.{child}"),
            "",
        );
    }
}

#[test]
fn legacy_extra_patches_distinguish_omission_null_disabled_and_fn_ownership() {
    let keys = wdeck_layouts::system_keys(DeviceKind::PocketDs);
    let apply = |preset, raw: &str| {
        serde_json::from_str::<LayoutPatch>(raw)
            .unwrap()
            .apply(preset)
            .unwrap()
    };
    let parent = apply(
        Preset::desktop(),
        r#"{"fn_bindings":{"extra":{"kind":"disabled"}}}"#,
    );
    let inherited = apply(parent.clone(), "{}");
    assert!(keys
        .default_action(Button::Extra, Some((&inherited, true)))
        .is_none());
    assert!(keys
        .default_action(Button::Extra, Some((&inherited, false)))
        .is_some());
    let cleared = apply(parent, r#"{"fn_bindings":{"extra":null}}"#);
    assert_eq!(
        keys.default_action(Button::Extra, Some((&cleared, true))),
        Some(SystemAction::Screenshot)
    );
    for patch in [
        r#"{"bindings":{"extra":{"kind":"disabled"}}}"#,
        r#"{"fn_button":"extra"}"#,
    ] {
        let preset = apply(cleared.clone(), patch);
        for layer in [false, true] {
            assert!(keys
                .default_action(Button::Extra, Some((&preset, layer)))
                .is_none());
        }
    }
    for kind in [DeviceKind::Odin3, DeviceKind::Ally, DeviceKind::Generic] {
        assert!(wdeck_layouts::system_keys(kind)
            .default_action(Button::Extra, None)
            .is_none());
    }
    assert!(!Button::Extra.reserved());
}

#[test]
fn named_xbox_game_and_temporary_screenshot_bindings_restore_the_builtin_mapping() {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default()
        .with_native(true)
        .with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 手柄");
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
    ui.set_xbox_run(&owner, Some(Uuid::new_v4()));
    let writes = db.total_changes();
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    for key in [
        "layout.temporary_edit",
        "layout.button.Extra",
        "layout.binding.tab.system",
        SCREENSHOT_KEY,
        "layout.save",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    let explicit = Binding::System {
        action: SystemAction::Screenshot,
    };
    let current = ui.preset(&db, Some(&owner)).unwrap();
    assert_eq!(current.mode, OutputMode::MappedXbox);
    assert_eq!(current.bindings[&Button::Extra], explicit);
    assert_eq!(db.total_changes(), writes);
    edit(&mut ui, &db, &mut page, "layout.temporary_clear", "");
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    for key in [
        "layout.owner_edit",
        "layout.button.South",
        "layout.binding.tab.system",
        SCREENSHOT_KEY,
        "layout.save",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().bindings[&Button::South],
        explicit
    );
    let value: String = db
        .query_row(
            "SELECT patch FROM wdeck_layout_xbox_patches_v1 WHERE owner=?1",
            [&owner],
            |r| r.get(0),
        )
        .unwrap();
    assert!(value.contains("screenshot"));
    page = ui.open(&db, None).unwrap().page.unwrap();
    new_xbox(&mut ui, &db, &mut page, "Named screenshot");
    for key in [
        "layout.layer",
        "layout.button.Extra",
        "layout.binding.tab.system",
        SCREENSHOT_KEY,
        "layout.save",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    let (legacy, current): (String, String) = db
        .query_row(
            "SELECT p.patch,x.patch FROM wdeck_layout_presets p
             JOIN wdeck_layout_xbox_presets_v1 x ON p.id=x.preset
             WHERE name='Named screenshot'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(!legacy.contains("screenshot") && current.contains("screenshot"));
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Named screenshot");
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().fn_bindings[&Button::Extra],
        explicit
    );
    // The ordinary Xbox override is kept even when a named base is active.
    // Select it explicitly before removing its binding for rollback.
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 游戏覆盖");
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().binding(Button::South),
        explicit
    );
    for key in [
        "layout.owner_edit",
        "layout.button.South",
        "layout.binding.inherit",
        "layout.save",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
    choose(&mut ui, &db, &mut page, "layout.assign", "Named screenshot");
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().fn_bindings[&Button::Extra],
        explicit
    );
    let id: String = db
        .query_row(
            "SELECT id FROM wdeck_layout_presets WHERE name='Named screenshot'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    page = ui.open(&db, None).unwrap().page.unwrap();
    for key in [
        &format!("layout.preset.{id}"),
        "layout.layer",
        "layout.button.Extra",
        "layout.binding.inherit",
        "layout.save",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
    let remaining: i64 = db
        .query_row(
            "SELECT count(*) FROM (
                SELECT patch FROM wdeck_layout_xbox_presets_v1
                UNION ALL SELECT patch FROM wdeck_layout_xbox_patches_v1
            ) WHERE patch LIKE '%screenshot%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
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

fn field<'a>(page: &'a Page, key: &str) -> &'a Field {
    page.fields.iter().find(|field| field.key == key).unwrap()
}

fn map_item<'a>(page: &'a Page, key: &str) -> &'a MapItem {
    page.device_map
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|item| item.key == key)
        .unwrap()
}

#[test]
fn generic_editor_tracks_reported_controls_across_nodes() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let add = |id, buttons, axes| {
        InputEvent::DeviceAdded(DeviceInfo {
            id,
            path: format!("dev{id}"),
            name: "partial".into(),
            buttons,
            axes,
        })
    };
    ui.event(&db, &add(1, vec![Button::South, Button::Home], vec![]))
        .unwrap();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    assert_eq!(page.device_map.as_ref().unwrap().items.len(), 1);
    assert!(page.field("layout.button.South").is_some());
    assert!(page.field("layout.stick.left").is_none());
    assert!(page.field("layout.button.LeftShoulder").is_none());
    page = ui
        .event(&db, &add(2, vec![Button::LeftShoulder], vec![Axis::RightX]))
        .unwrap()
        .page
        .unwrap();
    assert!(page.field("layout.stick.right").is_some());
    assert!(page.field("layout.button.LeftShoulder").is_some());
    edit(&mut ui, &db, &mut page, "layout.options", "");
    page = ui
        .event(&db, &InputEvent::DeviceRemoved { device: 2 })
        .unwrap()
        .page
        .unwrap();
    assert!(page.field("layout.trigger.press").is_none());
    let Control::Choice { items, .. } = &field(&page, "layout.fn.source").control else {
        panic!()
    };
    assert_eq!(items, &["未分配", "A"]);
}

#[test]
fn device_map_and_fn_settings_only_authorize_available_controls() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    for (device, back_keys, ds_keys) in [
        (DeviceKind::PocketDs, true, true),
        (DeviceKind::Odin3, true, false),
        (DeviceKind::Ally, true, false),
        (DeviceKind::Generic, false, false),
    ] {
        let mut ui = Layouts::default().with_device(device);
        let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
        edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
        let map = page.device_map.as_ref().unwrap();
        assert_eq!(map.device, device);
        assert!(!map.fn_layer);
        assert!(map
            .items
            .iter()
            .all(|item| page.accepts(page.revision, &item.key, "")));
        assert!(map.items.iter().all(|item| item.reset.is_empty()));
        assert_eq!(map_item(&page, "layout.button.South").other, "Enter");
        assert!(map_item(&page, "layout.button.South").inherited);
        assert!(page.field("layout.button.Home").is_none());
        assert!(page.field("layout.button.QuickAccess").is_none());
        for key in ["BackLeft", "BackRight"] {
            assert_eq!(
                page.field(&format!("layout.button.{key}")).is_some(),
                back_keys
            );
        }
        for key in ["Share", "Dots", "Extra"] {
            assert_eq!(
                page.field(&format!("layout.button.{key}")).is_some(),
                ds_keys
            );
        }
        assert!(page.field("layout.trigger.press").is_none());
        edit(&mut ui, &db, &mut page, "layout.options", "");
        assert!(page.device_map.is_none());
        assert!(page.field("layout.trigger.press").is_some());
        let Control::Choice { items, index } = &field(&page, "layout.fn.source").control else {
            panic!("Fn source must be a choice");
        };
        assert_eq!(
            items[*index],
            match device {
                DeviceKind::PocketDs => "LC",
                DeviceKind::Odin3 => "左背键",
                DeviceKind::Ally => "M2",
                DeviceKind::Generic => "未分配",
            }
        );
        assert!(!items
            .iter()
            .any(|item| ["Home", "快速访问"].contains(&item.as_str())));
        assert_eq!(items.iter().any(|item| item == "LC"), ds_keys);
        assert_eq!(
            items.iter().any(|item| item == "左背键"),
            device == DeviceKind::Odin3
        );
    }
}

#[test]
fn fn_modifier_hotspot_opens_its_option_and_keeps_dormant_bindings() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.BackLeft", "");
    let Control::Choice { items, index } = &field(&page, "layout.fn.source").control else {
        panic!("Fn source must be a choice");
    };
    assert_eq!(items[*index], "LC");
    let rc = items.iter().position(|item| item == "RC").unwrap();
    edit(&mut ui, &db, &mut page, "layout.fn.source", &rc.to_string());
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.button.BackLeft", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Escape");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.button.BackLeft", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
    edit(&mut ui, &db, &mut page, "layout.options", "");
    let Control::Choice { items, .. } = &field(&page, "layout.fn.source").control else {
        panic!("Fn source must be a choice");
    };
    let lc = items.iter().position(|item| item == "LC").unwrap();
    edit(&mut ui, &db, &mut page, "layout.fn.source", &lc.to_string());
    edit(&mut ui, &db, &mut page, "layout.back", "");
    for _ in 0..2 {
        let key = "layout.button.BackLeft";
        assert_eq!(field(&page, key).value, "Fn 修饰键");
        assert!(map_item(&page, key).reset.is_empty());
        assert!(page.field("layout.reset.BackLeft").is_none());
        edit(&mut ui, &db, &mut page, key, "");
        assert_eq!(page.id, "layout.options");
        assert_eq!(page.cursor, "layout.fn.source");
        assert!(page.field("layout.binding.keys").is_none());
        edit(&mut ui, &db, &mut page, "layout.back", "");
        edit(&mut ui, &db, &mut page, "layout.layer", "");
    }
    edit(&mut ui, &db, &mut page, "layout.button.BackLeft", "");
    edit(&mut ui, &db, &mut page, "layout.fn.source", "0");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert!(page.device_map.as_ref().unwrap().fn_layer);
    assert_eq!(field(&page, "layout.button.BackLeft").value, "Tab");
    assert_eq!(map_item(&page, "layout.button.BackLeft").other, "Escape");
    edit(&mut ui, &db, &mut page, "layout.button.BackLeft", "");
    assert_eq!(page.id, "layout.binding");
}

#[test]
fn keyboard_shortcut_inherits_through_named_owner_and_temporary_layouts() {
    let db = db();
    let keyboard = Binding::System {
        action: SystemAction::ToggleKeyboard,
    };
    for (source, allow_gamepad) in [(DESKTOP_ID, false), (GAMEPAD_ID, true)] {
        associate(&db, None, Some(source), allow_gamepad).unwrap();
        let builtin = preset_with_gamepad(&db, None, allow_gamepad).unwrap();
        assert_eq!(builtin.fn_button, Some(Button::BackLeft));
        assert_eq!(builtin.binding_for_layer(Button::Up, true), keyboard);

        let named = copy(&db, source, &format!("Copy of {source}"), allow_gamepad).unwrap();
        let owner = Uuid::new_v4().to_string();
        associate(&db, Some(&owner), Some(&named), allow_gamepad).unwrap();
        let layout = preset_with_gamepad(&db, Some(&owner), allow_gamepad).unwrap();
        assert_eq!(layout.fn_button, builtin.fn_button);
        assert_eq!(layout.binding_for_layer(Button::Up, true), keyboard);
    }

    let named = copy(&db, DESKTOP_ID, "Temporary shortcut", false).unwrap();
    let owner = Uuid::new_v4().to_string();
    associate(&db, Some(&owner), Some(&named), false).unwrap();
    let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    for key in [
        "layout.temporary_edit",
        "layout.layer",
        "layout.button.Up",
        "layout.binding.tab.system",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    let action = "layout.binding.system.ToggleKeyboard";
    assert_eq!(field(&page, action).label, "触摸键盘");
    assert_eq!(field(&page, action).value, "selected");
    edit(&mut ui, &db, &mut page, "layout.binding.inherit", "");
    assert_eq!(field(&page, "layout.button.Up").value, "Up");
    edit(&mut ui, &db, &mut page, "layout.button.Up", "");
    edit(&mut ui, &db, &mut page, "layout.binding.tab.system", "");
    edit(&mut ui, &db, &mut page, action, "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let layout = ui.preset(&db, Some(&owner)).unwrap();
    assert_eq!(layout.fn_button, Some(Button::BackLeft));
    assert_eq!(layout.binding(Button::Up), Binding::Key { key: Key::Up });
    assert_eq!(layout.binding_for_layer(Button::Up, true), keyboard);
}

#[test]
fn saved_layout_overrides_take_precedence_over_the_builtin_shortcut() {
    let db = db();
    let parent = copy(&db, DESKTOP_ID, "Existing parent", false).unwrap();
    let child = copy(&db, &parent, "Existing child", false).unwrap();
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id=?2",
        [&parent, &child],
    )
    .unwrap();
    let owner = Uuid::new_v4().to_string();
    associate(&db, Some(&owner), Some(&child), false).unwrap();
    let update = |id: &str, patch: &str| {
        db.execute(
            "UPDATE wdeck_layout_presets SET patch=?2 WHERE id=?1",
            [id, patch],
        )
        .unwrap();
    };
    update(
        &child,
        r#"{"bindings":{"back_left":{"kind":"key","key":"tab"}}}"#,
    );
    let layout = preset(&db, Some(&owner)).unwrap();
    assert_eq!(layout.fn_button, None);
    assert_eq!(
        layout.binding(Button::BackLeft),
        Binding::Key { key: Key::Tab }
    );

    update(&parent, r#"{"fn_button":"back_left"}"#);
    assert_eq!(
        preset(&db, Some(&owner)).unwrap().fn_button,
        Some(Button::BackLeft)
    );

    update(
        &parent,
        r#"{"fn_button":"back_right","fn_bindings":{"up":{"kind":"key","key":"escape"}}}"#,
    );
    let layout = preset(&db, Some(&owner)).unwrap();
    assert_eq!(layout.fn_button, Some(Button::BackRight));
    assert_eq!(
        layout.binding_for_layer(Button::Up, true),
        Binding::Key { key: Key::Escape }
    );

    db.execute(
        "UPDATE wdeck_layout_owners SET patches=?2 WHERE owner=?1",
        [
            owner.as_str(),
            r#"{"keyboard":{"fn_button":null,"fn_bindings":{"up":{"kind":"disabled"}}}}"#,
        ],
    )
    .unwrap();
    let layout = preset(&db, Some(&owner)).unwrap();
    assert_eq!(layout.fn_button, None);
    assert_eq!(
        layout.binding_for_layer(Button::Up, true),
        Binding::Disabled
    );

    db.execute(
        "UPDATE wdeck_layout_owners SET patches=?2 WHERE owner=?1",
        [
            owner.as_str(),
            r#"{"keyboard":{"fn_bindings":{"up":null}}}"#,
        ],
    )
    .unwrap();
    let layout = preset(&db, Some(&owner)).unwrap();
    assert_eq!(layout.fn_button, Some(Button::BackRight));
    assert_eq!(
        layout.binding_for_layer(Button::Up, true),
        Binding::Key { key: Key::Up }
    );
}

#[test]
fn preview_details_use_device_labels_and_include_fn_output() {
    let db = db();
    let id = copy(&db, DESKTOP_ID, "Layer previews", false).unwrap();
    let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, &format!("layout.preset.{id}"), "");
    edit(&mut ui, &db, &mut page, "layout.options", "");
    let Control::Choice { items, .. } = &field(&page, "layout.fn.source").control else {
        panic!("Fn source must be a choice");
    };
    let lc = items.iter().position(|item| item == "LC").unwrap();
    edit(&mut ui, &db, &mut page, "layout.fn.source", &lc.to_string());
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
    edit(&mut ui, &db, &mut page, "layout.button.East", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Escape");
    edit(&mut ui, &db, &mut page, "layout.button.West", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    edit(&mut ui, &db, &mut page, "layout.button.Share", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Space");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert!(page.field("layout.layer").is_none());
    assert_eq!(
        preview(&page, &id, "layout.button.BackLeft").value,
        "Fn 修饰键"
    );
    assert_eq!(preview(&page, &id, "layout.button.BackLeft").fn_value, None);
    assert_eq!(preview(&page, &id, "layout.button.East").fn_value, None);
    assert_eq!(preview(&page, &id, "layout.button.North").fn_value, None);
    assert_eq!(
        preview(&page, &id, "layout.button.West")
            .fn_value
            .as_deref(),
        Some("禁用")
    );
    assert_eq!(
        preview(&page, &id, "layout.button.South")
            .fn_value
            .as_deref(),
        Some("Tab")
    );
    assert_eq!(
        preview(&page, &id, "layout.button.Share")
            .fn_value
            .as_deref(),
        Some("Space")
    );
    assert_eq!(preview(&page, &id, "layout.button.South").value, "Enter");

    associate(&db, None, Some(&id), false).unwrap();
    let mut odin = Layouts::default().with_device(DeviceKind::Odin3);
    let device = DeviceInfo {
        id: 11,
        path: "fixture".into(),
        name: "fixture".into(),
        buttons: vec![Button::South, Button::BackLeft, Button::Share],
        axes: vec![],
    };
    odin.event(&db, &InputEvent::DeviceAdded(device)).unwrap();
    let mut page = odin
        .open(&db, Some(&Uuid::new_v4().to_string()))
        .unwrap()
        .page
        .unwrap();
    edit(&mut odin, &db, &mut page, "layout.effective", "");
    assert!(page.field("layout.effective.Share").is_none());
    assert_eq!(field(&page, "layout.effective.BackLeft").label, "左背键");
    assert_eq!(field(&page, "layout.effective.BackLeft").value, "Fn 修饰键");
    assert_eq!(
        field(&page, "layout.effective.South").value,
        "Enter · Fn Tab"
    );

    edit(&mut odin, &db, &mut page, "layout.back", "");
    edit(&mut odin, &db, &mut page, "layout.devices", "");
    edit(&mut odin, &db, &mut page, "layout.device.11", "");
    assert!(page.field("layout.test.button.Share").is_none());
    assert_eq!(
        field(&page, "layout.test.button.BackLeft").detail,
        "布局输出：Fn 修饰键"
    );
    assert_eq!(
        field(&page, "layout.test.button.South").detail,
        "布局输出：Enter · Fn Tab"
    );
}

#[test]
fn stick_reset_preview_compares_changed_parameters() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.deadzone", "25");
    edit(&mut ui, &db, &mut page, "layout.stick.hysteresis", "15");
    edit(&mut ui, &db, &mut page, "layout.stick.invert", "true");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.reset.left", "");
    let (current, restored) = page.note.split_once('\n').unwrap();
    assert!(current.contains("死区 25% · 滞回 15% · 反转纵轴"));
    assert!(restored.contains("死区"));
    assert!(restored.contains("滞回"));
    assert!(restored.ends_with("正常纵轴"));
}

#[test]
fn binding_categories_revoke_hidden_targets_and_keep_edit_layer() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    assert!(page.note.contains("Fn 层 · 当前：Enter"));
    assert_eq!(field(&page, "layout.binding.tab.main").value, "selected");
    assert!(field(&page, "layout.binding.key.W").inline);
    let back = field(&page, "layout.back").footer.unwrap();
    assert_eq!(back.nav, Nav::B);
    assert!(!back.show_hint);
    assert!(page.field("layout.binding.key.F1").is_none());
    assert!(page.field("layout.binding.mouse.Left").is_none());
    assert!(page.field("layout.binding.pad.North").is_none());

    let main_revision = page.revision;
    assert_eq!(
        field(&page, "layout.binding.next").footer.unwrap().nav,
        Nav::Rb
    );
    edit(&mut ui, &db, &mut page, "layout.binding.next", "");
    assert_eq!(
        field(&page, "layout.binding.tab.function").value,
        "selected"
    );
    assert!(page.field("layout.binding.key.F1").is_some());
    assert!(ui
        .edit(&db, main_revision, "layout.binding.key.W", "")
        .is_err());
    assert!(ui
        .edit(&db, page.revision, "layout.binding.key.W", "")
        .is_err());
    edit(&mut ui, &db, &mut page, "layout.binding.next", "");
    assert_eq!(field(&page, "layout.binding.tab.system").value, "selected");
    assert!(page.field("layout.binding.system.PowerMenu").is_some());
    assert!(page.field("layout.binding.system.Shutdown").is_none());
    edit(&mut ui, &db, &mut page, "layout.binding.tab.mouse", "");
    assert_eq!(field(&page, "layout.binding.tab.mouse").value, "selected");
    assert!(page.field("layout.binding.keys").is_some());
    assert!(page.field("layout.binding.scroll.left").is_some());
    edit(&mut ui, &db, &mut page, "layout.binding.mouse.Middle", "");
    assert!(page.device_map.as_ref().unwrap().fn_layer);
    assert_eq!(map_item(&page, "layout.button.South").other, "Enter");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert_eq!(
        ui.preset(&db, Some(&fixture_owner)).unwrap().fn_bindings[&Button::South],
        Binding::MouseButton {
            button: MouseButton::Middle
        }
    );
}

#[test]
fn group_menu_returns_to_the_original_category_and_rejects_stale_actions() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    for key in [
        "layout.temporary_edit",
        "layout.layer",
        "layout.button.South",
        "layout.binding.tab.system",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    let parent = page.clone();
    edit(&mut ui, &db, &mut page, "layout.binding.group", "");
    assert_eq!(page.style, Style::Menu);
    assert!(page.title.contains("Fn 层"));
    assert_eq!(page.cursor, "layout.group.custom");
    assert_eq!(field(&page, &page.cursor).value, "当前");
    assert_eq!(field(&page, "layout.back").footer.unwrap().nav, Nav::B);
    let menu_revision = page.revision;
    assert!(ui
        .edit(&db, parent.revision, "layout.binding.disable", "")
        .is_err());
    page = ui.back(&db).unwrap().page.unwrap();
    // The menu leaves the text editor. Returning must renew only the
    // text grant, with all settings and the category unchanged.
    let mut expected = parent.fields;
    let keys = expected
        .iter_mut()
        .find(|f| f.key == "layout.binding.keys")
        .unwrap();
    assert!((1..=parent.revision).contains(&keys.edit_generation));
    assert_ne!(page.revision, parent.revision);
    keys.edit_generation = page.revision;
    assert_eq!(page.fields, expected);
    assert_eq!(page.cursor, "layout.binding.group");
    assert!(ui
        .edit(&db, menu_revision, "layout.group.scroll", "")
        .is_err());
    edit(&mut ui, &db, &mut page, "layout.binding.group", "");
    edit(&mut ui, &db, &mut page, "layout.group.arrows", "");
    assert_eq!(page.id, "layout.binding");
    assert_eq!(field(&page, "layout.binding.tab.system").value, "selected");
    assert!(page.note.contains("当前：Down"));
    edit(&mut ui, &db, &mut page, "layout.binding.group", "");
    assert_eq!(page.cursor, "layout.group.arrows");
    edit(&mut ui, &db, &mut page, "layout.group.custom", "");
    assert_eq!(page.style, Style::Menu);
    edit(&mut ui, &db, &mut page, "layout.group.direction.Left", "");
    assert!(!page.dialog());
    page = ui.back(&db).unwrap().page.unwrap();
    assert_eq!(page.cursor, "layout.group.direction.Left");
    assert_eq!(field(&page, &page.cursor).value, "Left");
    page = ui.back(&db).unwrap().page.unwrap();
    assert_eq!(page.id, "layout.group");
    edit(&mut ui, &db, &mut page, "layout.group.scroll", "");
    assert_eq!(page.title, parent.title);
    assert_eq!(page.cursor, "layout.binding.group");
    assert_eq!(field(&page, "layout.binding.tab.system").value, "selected");
}

#[test]
fn group_schemes_preserve_other_bindings_when_a_direction_is_edited() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.options", "");
    let Control::Choice { items, .. } = &field(&page, "layout.fn.source").control else {
        panic!("Fn source must be a choice");
    };
    let index = items.iter().position(|item| item == "十字键上").unwrap();
    edit(
        &mut ui,
        &db,
        &mut page,
        "layout.fn.source",
        &index.to_string(),
    );
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.button.Right", "");
    edit(&mut ui, &db, &mut page, "layout.binding.group", "");
    edit(&mut ui, &db, &mut page, "layout.group.scroll", "");
    assert_eq!(page.id, "layout.binding");
    edit(&mut ui, &db, &mut page, "layout.binding.group", "");
    assert_eq!(page.cursor, "layout.group.scroll");
    edit(&mut ui, &db, &mut page, "layout.group.custom", "");
    assert!(page.field("layout.group.direction.Up").is_none());
    edit(&mut ui, &db, &mut page, "layout.group.direction.Right", "");
    edit(&mut ui, &db, &mut page, "layout.binding.tab.system", "");
    edit(
        &mut ui,
        &db,
        &mut page,
        "layout.binding.system.VolumeUp",
        "",
    );
    assert_eq!(page.style, Style::Menu);
    assert_eq!(page.cursor, "layout.group.direction.Right");
    for _ in 0..3 {
        edit(&mut ui, &db, &mut page, "layout.back", "");
    }
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.group", "");
    assert!(page.field("layout.group.pointer").is_none());
    assert!(page.field("layout.group.gamepad").is_none());
    edit(&mut ui, &db, &mut page, "layout.group.arrows", "");
    assert_eq!(page.id, "layout.binding");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let preset = ui.preset(&db, Some(&fixture_owner)).unwrap();
    assert_eq!(preset.fn_button, Some(Button::Up));
    assert!(!preset.bindings.contains_key(&Button::Up));
    assert_eq!(
        preset.binding(Button::Right),
        Binding::System {
            action: SystemAction::VolumeUp
        }
    );
    assert_eq!(
        preset.binding(Button::Left),
        Binding::Scroll {
            horizontal: -1,
            vertical: 0
        }
    );
    assert_eq!(
        preset.binding(Button::South),
        Binding::Key { key: Key::Down }
    );
    assert_eq!(preset.binding(Button::North), Binding::Key { key: Key::Up });
}

#[test]
fn editing_pointer_direction_requires_confirmation_and_clears_continuous_group() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.Up", "");
    edit(&mut ui, &db, &mut page, "layout.binding.group", "");
    edit(&mut ui, &db, &mut page, "layout.group.pointer", "");
    assert_eq!(page.id, "layout.binding");
    assert!(page.note.contains("当前：移动鼠标"));
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
    assert_eq!(page.style, Style::Confirm);
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert!(page.note.contains("当前：移动鼠标"));
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
    edit(&mut ui, &db, &mut page, "layout.group.confirm", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let preset = ui.preset(&db, Some(&fixture_owner)).unwrap();
    assert_eq!(preset.binding(Button::Up), Binding::Key { key: Key::Tab });
    for button in [Button::Left, Button::Right, Button::Down] {
        assert_eq!(preset.binding(button), Binding::Disabled);
    }
}

#[test]
fn stick_custom_conversion_preserves_tuning_and_tests_direction_reset() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.deadzone", "27");
    edit(&mut ui, &db, &mut page, "layout.stick.invert", "true");
    edit(&mut ui, &db, &mut page, "layout.stick.custom", "");
    assert_eq!(page.style, Style::Confirm);
    edit(&mut ui, &db, &mut page, "layout.back", "");
    let Control::Choice { items, index } = &field(&page, "layout.stick.mode").control else {
        panic!("Stick mode must be a choice");
    };
    assert_eq!(items[*index], "移动鼠标");
    edit(&mut ui, &db, &mut page, "layout.stick.custom", "");
    edit(&mut ui, &db, &mut page, "layout.group.confirm", "");
    edit(&mut ui, &db, &mut page, "layout.group.direction.Up", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Ctrl+F");
    assert_eq!(page.style, Style::Menu);
    assert_eq!(page.cursor, "layout.group.direction.Up");
    assert_eq!(field(&page, &page.cursor).value, "Control+F");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert_eq!(page.cursor, "layout.stick.custom");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let preset = ui.preset(&db, Some(&fixture_owner)).unwrap();
    assert_eq!(preset.left_stick.mode, StickMode::Directions);
    assert_eq!(preset.left_stick.deadzone, 0.27);
    assert_eq!(
        preset.left_stick.hysteresis,
        StickConfig::for_mode(StickMode::Directions).hysteresis
    );
    assert!(preset.left_stick.invert_y);
    assert_eq!(
        preset.stick_directions[0][0],
        Binding::Chord {
            keys: vec![Key::Control, Key::F]
        }
    );
    assert_eq!(preset.stick_directions[0][1], Binding::Disabled);
    assert_eq!(
        preset.binding(Button::LeftStick),
        Binding::MouseButton {
            button: MouseButton::Left
        }
    );
    assert_eq!(preset.right_stick.mode, StickMode::Mouse);
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.reset.left", "");
    assert!(page.note.contains("Control+F"));
    edit(&mut ui, &db, &mut page, "layout.reset.confirm", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert_eq!(
        ui.preset(&db, Some(&fixture_owner))
            .unwrap()
            .left_stick
            .mode,
        StickMode::Mouse
    );
}

#[test]
fn sparse_direction_overlays_track_base_and_round_trip_inheritance_tokens() {
    let parent = LayoutPatch {
        left_stick: Some(StickConfig::for_mode(StickMode::Directions)),
        left_directions: BTreeMap::from([(Direction::Up, Binding::Key { key: Key::W })]),
        fn_left_directions: Some(Some(BTreeMap::from([
            (Direction::Up, Some(Binding::Disabled)),
            (Direction::Left, Some(Binding::Key { key: Key::Left })),
        ]))),
        ..LayoutPatch::default()
    };
    let child = LayoutPatch {
        left_directions: BTreeMap::from([(Direction::Right, Binding::Key { key: Key::D })]),
        fn_left_directions: Some(Some(BTreeMap::from([(Direction::Up, None)]))),
        fn_right_directions: Some(None),
        ..LayoutPatch::default()
    };
    let wire = serde_json::to_value(&child).unwrap();
    assert!(wire["fn_left_directions"]
        .as_object()
        .unwrap()
        .contains_key("up"));
    assert!(wire["fn_left_directions"]["up"].is_null());
    assert!(wire
        .as_object()
        .unwrap()
        .contains_key("fn_right_directions"));
    assert!(wire["fn_right_directions"].is_null());
    let child: LayoutPatch = serde_json::from_value(wire).unwrap();
    let child = child
        .apply(parent.apply(Preset::desktop()).unwrap())
        .unwrap();
    let newest = LayoutPatch {
        left_directions: BTreeMap::from([(Direction::Up, Binding::Key { key: Key::F1 })]),
        ..LayoutPatch::default()
    }
    .apply(child)
    .unwrap();
    assert_eq!(
        newest.directions_for_layer(0, true),
        &[
            Binding::Key { key: Key::F1 },
            Binding::Key { key: Key::D },
            Binding::Disabled,
            Binding::Key { key: Key::Left },
        ]
    );
}

#[test]
fn fn_stick_direction_edits_keep_digital_mode_after_base_mode_changes() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.mode", "3");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.custom", "");
    edit(&mut ui, &db, &mut page, "layout.group.direction.Up", "");
    edit(&mut ui, &db, &mut page, "layout.binding.inherit", "");
    for _ in 0..2 {
        edit(&mut ui, &db, &mut page, "layout.back", "");
    }
    assert!(map_item(&page, "layout.stick.left").inherited);

    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.custom", "");
    edit(&mut ui, &db, &mut page, "layout.group.direction.Up", "");
    edit(&mut ui, &db, &mut page, "layout.binding.tab.system", "");
    edit(&mut ui, &db, &mut page, "layout.binding.system.Mute", "");
    for _ in 0..2 {
        edit(&mut ui, &db, &mut page, "layout.back", "");
    }
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.mode", "1");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");

    let changed = ui.preset(&db, Some(&fixture_owner)).unwrap();
    assert_eq!(changed.stick_for_layer(0, false).mode, StickMode::Mouse);
    assert_eq!(changed.stick_for_layer(0, true).mode, StickMode::Directions);
    assert_eq!(
        changed.directions_for_layer(0, true)[0],
        Binding::System {
            action: SystemAction::Mute
        }
    );
    assert_eq!(
        changed.directions_for_layer(0, true)[1],
        Binding::Key { key: Key::Right }
    );

    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.reset.left", "");
    assert!(page.note.contains("静音"));
    assert!(page.note.contains("继承基础层：移动鼠标"));
    edit(&mut ui, &db, &mut page, "layout.reset.confirm", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let restored = ui.preset(&db, Some(&fixture_owner)).unwrap();
    assert!(restored.fn_left_stick.is_none());
    assert!(restored.fn_stick_directions[0].is_none());
}

#[test]
fn existing_virtual_gamepad_editor_only_offers_supported_targets() {
    let db = db();
    let id = copy(&db, GAMEPAD_ID, "Virtual pad", true).unwrap();
    let mut ui = Layouts::new(true).with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, &format!("layout.preset.{id}"), "");
    assert!(page.field("layout.layer").is_some());
    edit(&mut ui, &db, &mut page, "layout.button.Share", "");
    for button in Button::ALL {
        let key = format!("layout.binding.pad.{button:?}");
        assert_eq!(page.field(&key).is_some(), button.virtual_target(), "{key}");
    }
    assert!(page.field("layout.binding.prev").is_none());
    assert!(page.field("layout.binding.next").is_none());
    assert!(page.field("layout.binding.keys").is_none());
    edit(&mut ui, &db, &mut page, "layout.binding.pad.South", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    associate(&db, None, Some(&id), true).unwrap();
    assert_eq!(
        preset_with_gamepad(&db, None, true)
            .unwrap()
            .binding(Button::Share),
        Binding::GamepadButton {
            button: Button::South
        }
    );
}

#[test]
fn fn_reset_masks_parent_override_and_preserves_other_parts_and_layers() {
    let db = db();
    let parent = copy(&db, DESKTOP_ID, "Fn parent", false).unwrap();
    let child = copy(&db, &parent, "Fn child", false).unwrap();
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id=?2",
        [&parent, &child],
    )
    .unwrap();
    let owner = Uuid::new_v4().to_string();
    associate(&db, Some(&owner), Some(&child), false).unwrap();
    let mut ui = Layouts::default().with_device(DeviceKind::Odin3);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(
        &mut ui,
        &db,
        &mut page,
        &format!("layout.preset.{parent}"),
        "",
    );
    edit(&mut ui, &db, &mut page, "layout.options", "");
    let Control::Choice { items, .. } = &field(&page, "layout.fn.source").control else {
        panic!("Fn source must be a choice");
    };
    let left_back = items.iter().position(|item| item == "左背键").unwrap();
    edit(
        &mut ui,
        &db,
        &mut page,
        "layout.fn.source",
        &left_back.to_string(),
    );
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert_eq!(field(&page, "layout.button.BackLeft").value, "Fn 修饰键");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.mode", "2");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.button.LeftStick", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    // Recreate an existing legacy child after the parent was edited.
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id=?2",
        [&parent, &child],
    )
    .unwrap();
    assert!(preview(&page, &parent, "layout.stick.left")
        .fn_value
        .is_some());
    edit(
        &mut ui,
        &db,
        &mut page,
        &format!("layout.preset.{child}"),
        "",
    );
    assert!(!page.device_map.as_ref().unwrap().fn_layer);
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Space");
    assert_eq!(map_item(&page, "layout.button.South").other, "Tab");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    let reset = map_item(&page, "layout.button.South").reset.clone();
    let editor_revision = page.revision;
    edit(&mut ui, &db, &mut page, &reset, "");
    assert_eq!(page.style, Style::Confirm);
    assert_eq!(page.cursor, "layout.back");
    assert!(page.note.contains("当前：Tab"));
    assert!(page.note.contains("继承基础层：Space"));
    assert_eq!(
        field(&page, "layout.reset.confirm").footer.unwrap().nav,
        Nav::Y
    );
    assert_eq!(field(&page, "layout.back").footer.unwrap().nav, Nav::B);
    assert!(ui.edit(&db, editor_revision, &reset, "").is_err());
    assert!(ui.edit(&db, page.revision, "layout.layer", "").is_err());
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert_eq!(field(&page, "layout.button.South").value, "Tab");
    edit(&mut ui, &db, &mut page, &reset, "");
    edit(&mut ui, &db, &mut page, "layout.reset.confirm", "");
    assert_eq!(field(&page, "layout.button.South").value, "Space");
    assert!(map_item(&page, "layout.button.South").reset.is_empty());
    assert!(map_item(&page, "layout.button.South").inherited);
    let reset = map_item(&page, "layout.stick.left").reset.clone();
    edit(&mut ui, &db, &mut page, &reset, "");
    edit(&mut ui, &db, &mut page, "layout.reset.confirm", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");

    let child_preset = preset(&db, Some(&owner)).unwrap();
    assert_eq!(child_preset.fn_button, Some(Button::BackLeft));
    assert!(!child_preset.fn_bindings.contains_key(&Button::South));
    assert_eq!(
        child_preset.binding(Button::South),
        Binding::Key { key: Key::Space }
    );
    assert_eq!(
        child_preset.fn_bindings[&Button::LeftStick],
        Binding::Disabled
    );
    assert_eq!(child_preset.fn_left_stick, None);
    associate(&db, Some(&owner), Some(&parent), false).unwrap();
    let parent_preset = preset(&db, Some(&owner)).unwrap();
    assert_eq!(
        parent_preset.fn_bindings[&Button::South],
        Binding::Key { key: Key::Tab }
    );
    assert_eq!(parent_preset.fn_left_stick.unwrap().mode, StickMode::Scroll);
}

#[test]
fn base_reset_cannot_confirm_after_preset_revision_changes() {
    let db = db();
    let id = copy(&db, DESKTOP_ID, "Reset validation", false).unwrap();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, &format!("layout.preset.{id}"), "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    edit(&mut ui, &db, &mut page, "layout.reset.South", "");
    assert!(page.note.contains("默认：Enter"));
    rename(&db, &id, "Renamed").unwrap();
    assert!(matches!(
        ui.edit(&db, page.revision, "layout.reset.confirm", ""),
        Err(LayoutError::Changed)
    ));
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert_eq!(field(&page, "layout.button.South").value, "禁用");
}

#[test]
fn editing_a_legacy_parent_preserves_child_fields_and_explicit_disables() {
    let db = db();
    let install = Uuid::new_v4().to_string();
    let parent = copy(&db, DESKTOP_ID, "父布局", false).unwrap();
    let child = copy(&db, &parent, "子布局", false).unwrap();
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id=?2",
        [&parent, &child],
    )
    .unwrap();
    associate(&db, Some(&install), Some(&child), false).unwrap();
    let mut ui = Layouts::new(false);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(
        &mut ui,
        &db,
        &mut page,
        &format!("layout.preset.{child}"),
        "",
    );
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    assert_eq!(
        preset(&db, Some(&install)).unwrap().binding(Button::South),
        Binding::Key { key: Key::Enter }
    );
    assert!(edit(&mut ui, &db, &mut page, "layout.save", "").changed);
    edit(
        &mut ui,
        &db,
        &mut page,
        &format!("layout.preset.{parent}"),
        "",
    );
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
    assert_eq!(
        field(&page, "layout.button.East").detail,
        "已覆盖 · 继承值 Escape"
    );
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert_eq!(preview(&page, &parent, "layout.button.East").value, "Space");
    let resolved = preset(&db, Some(&install)).unwrap();
    assert_eq!(resolved.binding(Button::South), Binding::Disabled);
    assert_eq!(
        resolved.binding(Button::East),
        Binding::Key { key: Key::Escape }
    );
    assert_eq!(resolved.binding(Button::Home), Binding::Disabled);
    assert_eq!(name(&db, Some(&install)).unwrap(), "子布局");
    page = ui.open(&db, Some(&install)).unwrap().page.unwrap();
    let summary = ui.summary(&db, Some(&install)).unwrap();
    assert_eq!(summary.name, "子布局");
    assert!(summary.detail.contains("游戏专用布局"));
    edit(&mut ui, &db, &mut page, "layout.effective", "");
    assert_eq!(field(&page, "layout.effective.South").detail, "子布局");
    assert_eq!(field(&page, "layout.effective.South").value, "禁用");
    assert_eq!(field(&page, "layout.effective.East").detail, "桌面键鼠");
    assert_eq!(field(&page, "layout.effective.East").value, "Escape");
    assert_eq!(
        field(&page, "layout.effective.LeftShoulder").detail,
        "桌面键鼠"
    );
    delete(&db, &parent).unwrap();
    assert_eq!(preset(&db, Some(&install)).unwrap(), resolved);
    delete(&db, &child).unwrap();
    assert_eq!(
        preset(&db, Some(&install)).unwrap(),
        preset(&db, None).unwrap()
    );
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
    let summary = ui.summary(&db, Some(&id)).unwrap();
    assert!(summary.detail.contains("游戏覆盖 1 项"));
    assert!(summary.detail.contains("本次覆盖 1 项"));
    assert!(!ui
        .summary(&db, Some(&other))
        .unwrap()
        .detail
        .contains("本次覆盖"));
    edit(&mut ui, &db, &mut page, "layout.effective", "");
    assert_eq!(field(&page, "layout.effective.South").detail, "本次覆盖");
    assert_eq!(field(&page, "layout.effective.South").value, "Control+S");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert!(edit(&mut ui, &db, &mut page, "layout.temporary_clear", "").changed);
    edit(&mut ui, &db, &mut page, "layout.effective", "");
    assert_eq!(field(&page, "layout.effective.South").detail, "游戏覆盖");
    assert_eq!(field(&page, "layout.effective.South").value, "禁用");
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
    assert_eq!(list(&db, false).unwrap().len(), 3);
    let pad = copy(&db, GAMEPAD_ID, "Custom Pad", true).unwrap();
    associate(&db, None, Some(&pad), true).unwrap();
    assert_eq!(preset(&db, None).unwrap().mode, OutputMode::KeyboardMouse);
    let fallback = Layouts::default().summary(&db, None).unwrap();
    assert_eq!(fallback.name, "桌面键鼠");
    assert!(fallback.detail.contains("已回退"));
    assert_eq!(
        preset_with_gamepad(&db, None, true).unwrap(),
        Preset {
            fn_bindings: wdeck_layouts::system_shortcuts(&db).unwrap().fn_bindings,
            ..Preset::gamepad()
        }
    );
    delete(&db, &pad).unwrap();
    assert_eq!(name(&db, None).unwrap(), "桌面键鼠");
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
fn vn_keys_pointer_and_scroll_follow_the_focused_receiver() {
    let db = db();
    let install = Uuid::new_v4().to_string();
    let layout = copy(&db, DESKTOP_ID, "阅读布局", false).unwrap();
    // Existing reading layouts remain usable after retiring the example entry.
    let patch = LayoutPatch {
        bindings: BTreeMap::from([
            (
                Button::West,
                Binding::Scroll {
                    horizontal: 0,
                    vertical: 1,
                },
            ),
            (
                Button::North,
                Binding::Scroll {
                    horizontal: 0,
                    vertical: -1,
                },
            ),
            (
                Button::RightShoulder,
                Binding::MouseButton {
                    button: MouseButton::Right,
                },
            ),
        ]),
        left_stick: Some(StickConfig {
            exponent: 2.5,
            ..StickConfig::for_mode(StickMode::Mouse)
        }),
        right_stick: Some(StickConfig {
            speed: 12.0,
            ..StickConfig::for_mode(StickMode::Scroll)
        }),
        ..LayoutPatch::default()
    };
    db.execute(
        "UPDATE wdeck_layout_presets SET patch=?1 WHERE id=?2",
        [&serde_json::to_string(&patch).unwrap(), &layout],
    )
    .unwrap();
    db.execute(
        "INSERT INTO wdeck_layout_mouse(preset,speed) VALUES(?1,400)",
        [&layout],
    )
    .unwrap();
    associate(&db, Some(&install), Some(&layout), false).unwrap();
    let ui = Layouts::default();
    let (worker, physical, output) = spawn_simulated().unwrap();
    let timeout = Duration::from_secs(2);
    let event =
        |expected: InputEvent| assert_eq!(worker.events.recv_timeout(timeout).unwrap(), expected);
    let begin = |generation| {
        worker
            .send(InputCommand::BeginFocus {
                generation,
                seat_sequence: None,
            })
            .unwrap();
        event(InputEvent::Stopped { generation });
    };
    let confirm = |generation, target, owner| {
        worker
            .send(InputCommand::ConfirmFocus {
                seat_sequence: None,
                keyboard_capture: None,
                generation,
                target,
                preset: ui.preset(&db, owner).unwrap(),
            })
            .unwrap();
        event(InputEvent::FocusReady { generation });
    };
    let info = DeviceInfo {
        id: 1,
        name: "fixture".into(),
        path: "fixture".into(),
        buttons: vec![
            Button::South,
            Button::RightShoulder,
            Button::North,
            Button::West,
        ],
        axes: vec![Axis::LeftX, Axis::RightY],
    };
    physical
        .send(PhysicalEvent::Connect {
            info: info.clone(),
            held: vec![],
            axes: [0.0; 6],
        })
        .unwrap();
    event(InputEvent::DeviceAdded(info));
    let button = |button, pressed| {
        physical
            .send(PhysicalEvent::Button {
                device: 1,
                button,
                pressed,
            })
            .unwrap()
    };
    let next = || output.recv_timeout(timeout).unwrap();
    let enter = |pressed| OutputEvent::Button(OutputButton::Key(Key::Enter), pressed);
    let right_click =
        |pressed| OutputEvent::Button(OutputButton::Mouse(MouseButton::Right), pressed);

    begin(1);
    confirm(1, Target::Game { window: 10 }, Some(&install));
    button(Button::South, true);
    button(Button::RightShoulder, true);
    button(Button::North, true);
    button(Button::North, false);
    assert_eq!(next(), enter(true));
    assert_eq!(next(), right_click(true));
    assert_eq!(next(), OutputEvent::Scroll(0, -1));

    begin(2);
    assert_eq!(next(), right_click(false));
    assert_eq!(next(), enter(false));
    confirm(2, Target::Ui { window: 20 }, None);
    button(Button::South, false);
    button(Button::RightShoulder, false);
    button(Button::North, true);
    button(Button::North, false);
    for pressed in [true, false] {
        event(InputEvent::Navigate {
            generation: 2,
            action: Navigation::Menu,
            pressed,
        });
    }
    assert!(output.try_recv().is_err());

    begin(3);
    confirm(3, Target::Game { window: 11 }, Some(&install));
    button(Button::West, true);
    button(Button::West, false);
    assert_eq!(next(), OutputEvent::Scroll(0, 1));
    physical
        .send(PhysicalEvent::Axis {
            device: 1,
            axis: Axis::LeftX,
            raw: 512,
            normalized: 0.5,
        })
        .unwrap();
    physical
        .send(PhysicalEvent::Axis {
            device: 1,
            axis: Axis::RightY,
            raw: -1024,
            normalized: -1.0,
        })
        .unwrap();
    let mut moved = false;
    let mut scrolled = false;
    let deadline = Instant::now() + timeout;
    while !moved || !scrolled {
        match output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {
            OutputEvent::Move(1..=2, 0) => moved = true,
            OutputEvent::Scroll(0, -1) => scrolled = true,
            other => panic!("unexpected stick output: {other:?}"),
        }
    }

    begin(4);
    while output.try_recv().is_ok() {}
    confirm(4, Target::Game { window: 12 }, None);
    button(Button::North, true);
    assert_eq!(
        next(),
        OutputEvent::Button(OutputButton::Key(Key::PageUp), true)
    );
    worker.send(InputCommand::Shutdown).unwrap();
    worker.thread.join().unwrap();
}

fn observed_axis(observation: Observation, raw: i32) -> InputEvent {
    InputEvent::Observed {
        observation,
        sample: DeviceSample::Axis {
            axis: Axis::LeftX,
            raw,
            normalized: 0.0,
        },
    }
}

#[test]
fn independent_layout_contexts_keep_drafts_but_never_reuse_a_page_or_device_grant() {
    let db = db();
    let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
    let a = Uuid::new_v4().to_string();
    let b = Uuid::new_v4().to_string();
    ui.event(&db, &InputEvent::DeviceAdded(fixture_pad()))
        .unwrap();
    let mut global = ui.resume(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut global, "layout.preset.desktop", "");
    edit(&mut ui, &db, &mut global, "layout.button.South", "");
    edit(&mut ui, &db, &mut global, "layout.binding.keys", "Tab");
    let mut game = ui.resume(&db, Some(&a)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut game, "layout.owner_edit", "");
    edit(&mut ui, &db, &mut game, "layout.button.South", "");
    edit(&mut ui, &db, &mut game, "layout.binding.keys", "Space");
    let mut other = ui.resume(&db, Some(&b)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut other, "layout.devices", "");
    let old = edit(&mut ui, &db, &mut other, "layout.device.22", "")
        .start_observation
        .unwrap();
    let speed = ui.open_launch(&db, &a).unwrap();
    assert!(matches!(
        speed.commands.as_slice(),
        [InputCommand::StopObservation(stopped)] if *stopped == old
    ));
    assert_eq!(speed.page.unwrap().id, "layout.launch");
    assert!(ui.back(&db).unwrap().back);
    let launch = ui.open_launch(&db, &a).unwrap().page.unwrap();
    assert_eq!(launch.id, "layout.launch");
    assert!(ui.back(&db).unwrap().back);
    let mut restored = ui.resume(&db, Some(&a)).unwrap().page.unwrap();
    assert_eq!(restored.device_map, game.device_map);
    assert!(restored.device_map.is_some());
    assert_ne!(restored.revision, game.revision);
    for issued in [game.revision, global.revision, launch.revision] {
        assert!(ui.edit(&db, issued, "layout.save", "").is_err());
    }
    let saved = edit(&mut ui, &db, &mut restored, "layout.save", "");
    assert!(saved.launch.is_none());
    assert_eq!(
        ui.preset(&db, Some(&a)).unwrap().binding(Button::South),
        Binding::Key { key: Key::Space }
    );
    let mut restored = ui.resume(&db, None).unwrap().page.unwrap();
    assert_eq!(restored.device_map, global.device_map);
    edit(&mut ui, &db, &mut restored, "layout.save", "");
    let set = restored.cursor.replace("layout.preset.", "layout.default.");
    edit(&mut ui, &db, &mut restored, &set, "");
    assert_eq!(
        ui.preset(&db, None).unwrap().binding(Button::South),
        Binding::Key { key: Key::Tab }
    );
    let mut devices = ui.resume(&db, Some(&b)).unwrap().page.unwrap();
    assert_eq!(devices.id, "layout.devices");
    assert!(!ui.observing_device());
    let new = edit(&mut ui, &db, &mut devices, "layout.device.22", "")
        .start_observation
        .unwrap();
    assert_ne!(new, old);
    let stale = InputEvent::Observed {
        observation: old,
        sample: DeviceSample::Button {
            button: Button::South,
            pressed: true,
        },
    };
    assert!(ui.event(&db, &stale).unwrap().page.is_none());
    ui.resume(&db, None).unwrap();
    ui.close();
    assert_eq!(
        ui.resume(&db, Some(&b)).unwrap().page.unwrap().id,
        "layout.main"
    );
}

#[test]
fn resumed_draft_does_not_overwrite_another_contexts_shared_preset() {
    let db = db();
    let id = copy(&db, DESKTOP_ID, "Shared", false).unwrap();
    let a = Uuid::new_v4().to_string();
    let b = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    for (owner, key) in [(&a, "Tab"), (&b, "Space")] {
        let mut page = ui.resume(&db, Some(owner)).unwrap().page.unwrap();
        edit(&mut ui, &db, &mut page, "layout.library", "");
        edit(&mut ui, &db, &mut page, &format!("layout.preset.{id}"), "");
        edit(&mut ui, &db, &mut page, "layout.button.South", "");
        edit(&mut ui, &db, &mut page, "layout.binding.keys", key);
        if owner == &b {
            edit(&mut ui, &db, &mut page, "layout.save", "");
        }
    }
    let restored = ui.resume(&db, Some(&a)).unwrap().page.unwrap();
    assert_eq!(restored.id, "layout.editor");
    assert_eq!(
        ui.edit(&db, restored.revision, "layout.save", "")
            .unwrap_err(),
        LayoutError::Changed
    );
    associate(&db, Some(&a), Some(&id), false).unwrap();
    assert_eq!(
        ui.preset(&db, Some(&a)).unwrap().binding(Button::South),
        Binding::Key { key: Key::Space }
    );
}

#[test]
fn suspended_game_override_rechecks_its_parent_but_tracks_independent_speed_changes() {
    let db = db();
    let id = copy(&db, DESKTOP_ID, "Parent", false).unwrap();
    let game = Uuid::new_v4().to_string();
    associate(&db, Some(&game), Some(&id), false).unwrap();
    let mut ui = Layouts::default();
    let mut page = ui.resume(&db, Some(&game)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.owner_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
    let mut speed = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut speed, "mouse.left", "1500");
    page = ui.resume(&db, Some(&game)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert_eq!(ui.preset(&db, Some(&game)).unwrap().left_stick.speed, 1500.);
    edit(&mut ui, &db, &mut page, "layout.owner_edit", "");
    let mut global = ui.resume(&db, None).unwrap().page.unwrap();
    edit(
        &mut ui,
        &db,
        &mut global,
        &format!("layout.preset.{id}"),
        "",
    );
    edit(&mut ui, &db, &mut global, "layout.button.East", "");
    edit(&mut ui, &db, &mut global, "layout.binding.keys", "Space");
    edit(&mut ui, &db, &mut global, "layout.save", "");
    page = ui.resume(&db, Some(&game)).unwrap().page.unwrap();
    assert_eq!(
        ui.edit(&db, page.revision, "layout.save", "").unwrap_err(),
        LayoutError::Changed
    );
    ui.resume(&db, None).unwrap();
    ui.retain_installations(std::iter::empty());
    let fresh = ui.resume(&db, Some(&game)).unwrap().page.unwrap();
    assert_eq!(fresh.id, "layout.main");
}

#[test]
fn observation_interruption_retains_the_mapping_draft() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.keys", "Tab");
    let stop = ui.stop_observation(&db).unwrap();
    assert!(stop.commands.is_empty() && stop.page.is_none());
    assert_ne!(
        ui.preset(&db, Some(&fixture_owner))
            .unwrap()
            .binding(Button::South),
        Binding::Key { key: Key::Tab }
    );
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert_eq!(
        ui.preset(&db, Some(&fixture_owner))
            .unwrap()
            .binding(Button::South),
        Binding::Key { key: Key::Tab }
    );
}

#[test]
fn only_the_current_observer_can_lose_its_sampling_channel() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    ui.event(&db, &InputEvent::DeviceAdded(fixture_pad()))
        .unwrap();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.devices", "");
    let test = edit(&mut ui, &db, &mut page, "layout.device.22", "")
        .start_observation
        .unwrap();
    let calibration = edit(&mut ui, &db, &mut page, "layout.test.axis.LeftX", "")
        .start_observation
        .unwrap();
    for stale in [
        test,
        Observation {
            device: 23,
            ..calibration
        },
    ] {
        assert!(ui
            .event(&db, &InputEvent::ObservationLost(stale))
            .unwrap()
            .page
            .is_none());
        assert!(ui.observing_device());
    }
    let lost = ui
        .event(&db, &InputEvent::ObservationLost(calibration))
        .unwrap();
    assert_eq!(lost.page.unwrap().id, "layout.devices");
    assert!(!ui.observing_device());
    assert!(ui
        .event(&db, &observed_axis(calibration, 777))
        .unwrap()
        .page
        .is_none());
    assert!(ui.edit(&db, page.revision, "layout.cal.apply", "").is_err());
}

#[test]
fn interrupted_calibration_cannot_receive_stale_samples_or_commit() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    ui.event(&db, &InputEvent::DeviceAdded(fixture_pad()))
        .unwrap();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.devices", "");
    let button = |observation| InputEvent::Observed {
        observation,
        sample: DeviceSample::Button {
            button: Button::South,
            pressed: true,
        },
    };
    let start = |ui: &mut Layouts, page: &mut Page| {
        edit(ui, &db, page, "layout.device.22", "")
            .start_observation
            .unwrap()
    };
    let calibrate = |ui: &mut Layouts, page: &mut Page| {
        let next = edit(ui, &db, page, "layout.test.axis.LeftX", "")
            .start_observation
            .unwrap();
        assert!(field(page, "layout.cal.neutral").disabled);
        *page = ui
            .event(&db, &observed_axis(next, 0))
            .unwrap()
            .page
            .unwrap();
        edit(ui, &db, page, "layout.cal.neutral", "");
        next
    };
    let first = start(&mut ui, &mut page);
    let old = calibrate(&mut ui, &mut page);
    ui.event(&db, &observed_axis(old, -500)).unwrap();
    let ready = ui
        .event(&db, &observed_axis(old, 500))
        .unwrap()
        .page
        .unwrap();
    assert!(!field(&ready, "layout.cal.apply").disabled);
    let stopped = ui.stop_observation(&db).unwrap();
    assert!(
        matches!(stopped.commands.as_slice(), [InputCommand::StopObservation(token)] if *token == old)
    );
    page = stopped.page.unwrap();
    assert_eq!(page.id, "layout.devices");
    assert!(ui.stop_observation(&db).unwrap().commands.is_empty());
    assert!(ui
        .edit(&db, ready.revision, "layout.cal.apply", "")
        .is_err());
    assert!(ui
        .event(&db, &observed_axis(old, 777))
        .unwrap()
        .page
        .is_none());
    let test = start(&mut ui, &mut page);
    assert!(test.generation > old.generation);
    assert!(ui.event(&db, &button(first)).unwrap().page.is_none());
    assert!(ui
        .event(&db, &button(Observation { device: 23, ..test }))
        .unwrap()
        .page
        .is_none());
    assert!(ui.event(&db, &button(test)).unwrap().page.is_some());
    let current = calibrate(&mut ui, &mut page);
    for stale in [
        old,
        test,
        Observation {
            device: 23,
            ..current
        },
    ] {
        assert!(ui
            .event(&db, &observed_axis(stale, -800))
            .unwrap()
            .page
            .is_none());
    }
    ui.event(&db, &observed_axis(current, 600)).unwrap();
    assert!(ui.edit(&db, page.revision, "layout.cal.apply", "").is_err());
    let fresh = ui
        .event(&db, &observed_axis(current, -200))
        .unwrap()
        .page
        .unwrap();
    assert_eq!(field(&fresh, "layout.cal.minimum").value, "-200");
    assert_eq!(field(&fresh, "layout.cal.maximum").value, "600");
    let back = ui.back(&db).unwrap();
    assert!(
        matches!(back.commands.as_slice(), [InputCommand::StopObservation(token)] if *token == current)
    );
    let resumed = back.start_observation.unwrap();
    assert!(resumed.generation > current.generation);
    let switch = ui.open(&db, Some(&Uuid::new_v4().to_string())).unwrap();
    assert!(
        matches!(switch.commands.as_slice(), [InputCommand::StopObservation(token)] if *token == resumed)
    );
    assert!(ui.event(&db, &button(resumed)).unwrap().page.is_none());
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM wdeck_layout_calibrations", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap(),
        0
    );
}

fn fixture_pad() -> DeviceInfo {
    DeviceInfo {
        id: 22,
        name: "Fixture pad".into(),
        path: "/dev/input/by-id/usb-fixture".into(),
        buttons: vec![Button::South, Button::LeftTrigger, Button::QuickAccess],
        axes: vec![Axis::LeftX, Axis::LeftTrigger],
    }
}

#[test]
fn replacing_a_device_with_the_same_id_retires_its_calibration() {
    let db = db();
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    ui.event(&db, &InputEvent::DeviceAdded(fixture_pad()))
        .unwrap();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.devices", "");
    edit(&mut ui, &db, &mut page, "layout.device.22", "");
    edit(&mut ui, &db, &mut page, "layout.test.axis.LeftX", "");
    let mut replacement = fixture_pad();
    replacement.path = "/dev/input/by-id/replacement".into();
    let effect = ui
        .event(&db, &InputEvent::DeviceAdded(replacement))
        .unwrap();
    assert!(!ui.observing_device());
    assert_eq!(effect.page.unwrap().id, "layout.devices");
    assert!(ui
        .edit(&db, page.revision, "layout.cal.neutral", "")
        .is_err());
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
    let fixture_owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default();
    let info = DeviceInfo {
        path: path.into(),
        ..fixture_pad()
    };
    ui.event(&db, &InputEvent::DeviceAdded(info.clone()))
        .unwrap();
    let mut page = ui.open(&db, Some(&fixture_owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.devices", "");
    let observer = edit(&mut ui, &db, &mut page, "layout.device.22", "");
    let test = observer.start_observation.unwrap();
    assert_eq!(test.device, 22);
    let changed = ui
        .event(
            &db,
            &InputEvent::Observed {
                observation: test,
                sample: DeviceSample::Button {
                    button: Button::South,
                    pressed: true,
                },
            },
        )
        .unwrap()
        .page
        .unwrap();
    assert_eq!(changed.revision, page.revision);
    assert_eq!(
        field(&changed, "layout.test.button.South").detail,
        "布局输出：Enter"
    );
    assert_eq!(
        changed
            .fields
            .iter()
            .find(|field| field.key == "layout.test.button.South")
            .unwrap()
            .value,
        "按下"
    );
    let effect = edit(&mut ui, &db, &mut page, "layout.test.axis.LeftX", "");
    let observation = effect.start_observation.unwrap();
    assert!(observation.generation > test.generation);
    assert!(
        matches!(effect.commands.as_slice(), [InputCommand::StopObservation(old)] if *old == test)
    );
    let update = |ui: &mut Layouts, raw| ui.event(&db, &observed_axis(observation, raw)).unwrap();
    page = update(&mut ui, 30).page.unwrap();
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
    let [InputCommand::StopObservation(stopped), InputCommand::SetCalibration {
        device,
        axis,
        calibration,
    }] = effect.commands.as_slice()
    else {
        panic!("incorrect calibration commands")
    };
    assert_eq!(*stopped, observation);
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
    let next = edit(&mut ui, &db, &mut page, "layout.device.22", "")
        .start_observation
        .unwrap();
    assert!(next.generation > observation.generation);
    let removed = ui
        .event(&db, &InputEvent::DeviceRemoved { device: 22 })
        .unwrap();
    assert!(matches!(
        removed.commands.as_slice(),
        [InputCommand::StopObservation(old)] if *old == next
    ));
    assert_eq!(removed.page.unwrap().id, "layout.devices");
    assert!(!ui.observing_device());
    devices[0].calibration.clear();
    apply_saved_calibrations(&db, &mut devices).unwrap();
    assert_eq!(devices[0].calibration[&Axis::LeftX], *calibration);
}

#[test]
fn first_launch_is_transactional_and_new_preset_returns_selected() {
    let db = db();
    let id = Uuid::new_v4().to_string();
    let mut ui = Layouts::default().with_native(true);
    assert!(ui.needs_choice(&db, &id).unwrap());
    let mut p = ui.open_launch(&db, &id).unwrap().page.unwrap();
    assert_eq!(field(&p, "layout.new").control, Control::Link);
    assert_eq!(field(&p, "layout.launch").control, Control::Action);
    edit(&mut ui, &db, &mut p, "layout.new", "");
    assert_eq!(p.id, "layout.create");
    edit(&mut ui, &db, &mut p, "layout.name", "Cancelled");
    edit(&mut ui, &db, &mut p, "layout.back", "");
    edit(&mut ui, &db, &mut p, "layout.back", "");
    assert_eq!(p.id, "layout.launch");
    assert_eq!(list(&db, false).unwrap().len(), 2);
    assert!(ui.back(&db).unwrap().back);
    assert!(ui.needs_choice(&db, &id).unwrap());
    p = ui.open_launch(&db, &id).unwrap().page.unwrap();
    let stale = p.revision;
    edit(&mut ui, &db, &mut p, "layout.new", "");
    edit(&mut ui, &db, &mut p, "layout.base", "0");
    edit(&mut ui, &db, &mut p, "layout.name", "Reader");
    edit(&mut ui, &db, &mut p, "layout.button.South", "");
    edit(&mut ui, &db, &mut p, "layout.binding.disable", "");
    edit(&mut ui, &db, &mut p, "layout.save", "");
    assert_eq!(p.id, "layout.launch");
    let wdeck_protocol::Control::Choice { items, index } = &field(&p, "layout.pick").control else {
        panic!()
    };
    assert_eq!(items[*index], "Reader");
    assert!(ui.needs_choice(&db, &id).unwrap());
    assert!(ui.edit(&db, stale, "layout.launch", "").is_err());
    let effect = edit(&mut ui, &db, &mut p, "layout.launch", "");
    assert_eq!(effect.launch.as_deref(), Some(id.as_str()));
    assert!(effect.back && effect.changed && !effect.default_changed);
    assert!(!ui.needs_choice(&db, &id).unwrap());
    let stored = ui.preset(&db, Some(&id)).unwrap();
    assert_eq!(stored.binding(Button::South), Binding::Disabled);
    assert_eq!(
        stored.binding(Button::West),
        Preset::desktop().binding(Button::West)
    );
    assert!(ui.edit(&db, p.revision, "layout.launch", "").is_err());
}

#[test]
fn follow_default_and_xbox_are_explicit_per_install_choices() {
    let db = db();
    let id = Uuid::new_v4().to_string();
    let mut ui = Layouts::default().with_native(true);
    let mut p = ui.open_launch(&db, &id).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut p, "layout.pick", "1");
    assert!(ui.needs_choice(&db, &id).unwrap());
    edit(&mut ui, &db, &mut p, "layout.launch", "");
    assert_eq!(ui.preset(&db, Some(&id)).unwrap(), expected_xbox(&db));
    assert_eq!(
        ui.preset(&db, None).unwrap(),
        wdeck_layouts::system_shortcuts(&db).unwrap()
    );
    assert_eq!(
        Layouts::default().preset(&db, Some(&id)).unwrap(),
        wdeck_layouts::system_shortcuts(&db).unwrap()
    );
    p = ui.open(&db, Some(&id)).unwrap().page.unwrap();
    assert!(p.field("layout.owner_edit").is_some());
    assert!(field(&p, "layout.temporary_edit").disabled);
    edit(&mut ui, &db, &mut p, "layout.assign", "0");
    assert_eq!(
        ui.preset(&db, Some(&id)).unwrap(),
        wdeck_layouts::system_shortcuts(&db).unwrap()
    );
    assert!(!ui.needs_choice(&db, &id).unwrap());
    assert!(ui.needs_choice(&db, &Uuid::new_v4().to_string()).unwrap());
}

#[test]
fn speed_follows_global_through_stick_edits_and_copies_are_independent() {
    let db = db();
    let mut ui = Layouts::default();
    let id = copy(&db, DESKTOP_ID, "测试", false).unwrap();
    let owner = Uuid::new_v4().to_string();
    associate(&db, Some(&owner), Some(&id), false).unwrap();
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, &format!("layout.preset.{id}"), "");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.deadzone", "20");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    assert!(edit(&mut ui, &db, &mut page, "mouse.left", "1500").speed_changed);
    edit(&mut ui, &db, &mut page, "mouse.link", "false");
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().right_stick.speed,
        1500.
    );
    edit(&mut ui, &db, &mut page, "mouse.right", "650");
    assert!(ui.back(&db).unwrap().back);
    let check = |ui: &Layouts, owner: &str, l: f32, r: f32| {
        let p = ui.preset(&db, Some(owner)).unwrap();
        assert_eq!((p.left_stick.speed, p.right_stick.speed), (l, r));
        assert_eq!(p.left_stick.deadzone, 0.2);
    };
    check(&ui, &owner, 1500., 650.);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, &format!("layout.preset.{id}"), "");
    edit(&mut ui, &db, &mut page, "layout.options", "");
    edit(&mut ui, &db, &mut page, "layout.speed", "");
    assert!(ui.edit(&db, page.revision, "mouse.left", "900").is_err());
    edit(&mut ui, &db, &mut page, "mouse.inherit", "false");
    check(&ui, &owner, 1500., 650.);
    edit(&mut ui, &db, &mut page, "mouse.link", "true");
    edit(&mut ui, &db, &mut page, "mouse.left", "900");
    check(&ui, &owner, 900., 900.);
    let second = copy(&db, &id, "复制", false).unwrap();
    let other = Uuid::new_v4().to_string();
    associate(&db, Some(&other), Some(&second), false).unwrap();
    edit(&mut ui, &db, &mut page, "mouse.inherit", "true");
    check(&ui, &owner, 1500., 650.);
    check(&Layouts::default(), &other, 900., 900.);
}

#[test]
fn fine_mouse_step_survives_round_numbers_and_reset_until_page_exit() {
    let db = db();
    db.execute(
        "INSERT INTO wdeck_layout_mouse(preset,speed) VALUES('',647)",
        [],
    )
    .unwrap();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    for value in ["648", "649", "650", "651", "17", "1000", "1001"] {
        edit(&mut ui, &db, &mut page, "mouse.left", value);
        assert!(matches!(
            field(&page, "mouse.left").control,
            wdeck_protocol::Control::Range { step: 1, .. }
        ));
    }
    edit(&mut ui, &db, &mut page, "mouse.left", "1000");
    assert!(ui.back(&db).unwrap().back);
    let page = ui.open(&db, None).unwrap().page.unwrap();
    assert!(matches!(
        field(&page, "mouse.left").control,
        wdeck_protocol::Control::Range { step: 50, .. }
    ));
}

#[test]
fn library_is_grouped_and_preview_is_read_only() {
    let db = db();
    let mut ui = Layouts::default()
        .with_native(true)
        .with_device(DeviceKind::PocketDs);
    let before = db.total_changes();
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    assert_eq!(page.id, "layout.library");
    assert_eq!(page.cursor, "layout.preset.desktop");
    assert_eq!(page.layout_library.as_ref().unwrap().presets.len(), 2);
    assert!(page.fields.iter().all(|f| f.section != "我的预设"));
    for old in [
        "layout.new",
        "layout.temporary_edit",
        "layout.devices",
        "layout.shortcuts",
        "layout.layer",
        "layout.preset.example-vn",
        "layout.more.desktop",
        "layout.more.xbox",
        "layout.default.desktop",
        "layout.effective",
        "layout.edit",
    ] {
        assert!(page.field(old).is_none());
        assert!(ui.edit(&db, page.revision, old, "").is_err());
    }
    assert_eq!(
        preview(&page, "desktop", "layout.button.Up")
            .fn_value
            .as_deref(),
        Some("触摸键盘")
    );
    for key in ["layout.preset.desktop", "layout.preset.xbox"] {
        assert_eq!(field(&page, key).control, Control::Link);
        assert_eq!(field(&page, "layout.defaults").control, Control::Action);
        let preview = page.layout_library.as_ref().unwrap();
        let bindings = &preview
            .presets
            .iter()
            .find(|p| p.key == key)
            .unwrap()
            .bindings;
        for control in [
            "layout.stick.left",
            "layout.stick.right",
            "layout.button.South",
            "layout.button.East",
            "layout.button.West",
            "layout.button.North",
        ] {
            assert!(bindings
                .iter()
                .any(|b| b.key == control && !b.value.is_empty()));
        }
        edit(&mut ui, &db, &mut page, key, "");
        for entry in ["layout.options", "layout.button.South", "layout.stick.left"] {
            assert_eq!(field(&page, entry).control, Control::Link);
        }
        assert!(!page.device_map.as_ref().unwrap().fn_layer);
        edit(&mut ui, &db, &mut page, "layout.layer", "");
        assert!(page.device_map.as_ref().unwrap().fn_layer);
        edit(&mut ui, &db, &mut page, "layout.back", "");
        assert_eq!(page.id, "layout.library");
        assert!(page.field("layout.layer").is_none());
        assert!(!ui.has_draft());
    }
    assert_eq!(db.total_changes(), before);
    assert!(ui.back(&db).unwrap().back);
}

fn preview<'a>(page: &'a Page, id: &str, key: &str) -> &'a wdeck_protocol::LayoutBinding {
    page.layout_library
        .as_ref()
        .unwrap()
        .presets
        .iter()
        .find(|p| p.key == format!("layout.preset.{id}"))
        .unwrap()
        .bindings
        .iter()
        .find(|b| b.key == key)
        .unwrap()
}

fn new_xbox(ui: &mut Layouts, db: &Connection, page: &mut Page, name: &str) {
    edit(ui, db, page, "layout.preset.xbox", "");
    edit(ui, db, page, "layout.options", "");
    edit(ui, db, page, "layout.name", name);
    edit(ui, db, page, "layout.back", "");
}

fn choose(ui: &mut Layouts, db: &Connection, page: &mut Page, key: &str, label: &str) {
    let Control::Choice { items, .. } = &field(page, key).control else {
        panic!("{key} is not a choice");
    };
    let index = items
        .iter()
        .position(|item| item == label)
        .unwrap_or_else(|| panic!("{label} missing in {items:?}"));
    edit(ui, db, page, key, &index.to_string());
}

#[test]
fn xbox_builtin_copy_and_manual_selection_share_the_same_compiled_layout() {
    use wdeck_layouts::BuiltinLayout;
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::new(false).with_native(true);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    new_xbox(&mut ui, &db, &mut page, "Same controls");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    for name in ["Xbox 手柄", "Same controls"] {
        choose(&mut ui, &db, &mut page, "layout.assign", name);
        let writes = db.total_changes();
        let actual = ui.preset(&db, Some(&owner)).unwrap();
        assert_eq!(actual.mode, OutputMode::MappedXbox);
        assert_eq!(actual, expected_xbox(&db));
        assert_eq!(BuiltinLayout::Xbox.preset(&db).unwrap(), actual);
        let summary = ui.summary(&db, Some(&owner)).unwrap();
        assert_eq!(summary.name, name);
        assert!(summary.detail.contains("Xbox 同键输出"));
        assert_eq!(db.total_changes(), writes);
    }
}

#[test]
fn xbox_game_overrides_keep_keyboard_associations_and_can_return_to_same_keys() {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let keyboard = copy(&db, DESKTOP_ID, "Keyboard", false).unwrap();
    associate(&db, Some(&owner), Some(&keyboard), false).unwrap();
    let mut ui = Layouts::default()
        .with_native(true)
        .with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 手柄");
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
    let old_assignment: String = db
        .query_row(
            "SELECT preset FROM wdeck_layout_owners WHERE owner=?1",
            [&owner],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_assignment, keyboard);
    edit(&mut ui, &db, &mut page, "layout.owner_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    assert!(page.field("layout.binding.pad.BackLeft").is_none());
    assert!(page.field("layout.binding.tab.function").is_some());
    edit(&mut ui, &db, &mut page, "layout.binding.pad.East", "");
    edit(&mut ui, &db, &mut page, "layout.layer", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(
        &mut ui,
        &db,
        &mut page,
        "layout.binding.keys",
        "Ctrl+Shift+S",
    );
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let profile = ui.preset(&db, Some(&owner)).unwrap();
    assert_eq!(profile.mode, OutputMode::MappedXbox);
    assert_eq!(
        profile.binding(Button::South),
        Binding::GamepadButton {
            button: Button::East
        }
    );
    assert_eq!(
        profile.binding_for_layer(Button::South, true),
        Binding::Chord {
            keys: vec![Key::Control, Key::Shift, Key::S]
        }
    );
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 手柄");
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 游戏覆盖");
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), profile);

    // The earlier program selects its own Xbox mode and advances the legacy
    // owner revision. No Xbox companion row is visible to it.
    db.execute(
        "UPDATE wdeck_layout_owners SET preset=NULL,revision=revision+1 WHERE owner=?1",
        [&owner],
    )
    .unwrap();
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 游戏覆盖");
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), profile);
}

#[test]
fn named_xbox_retains_a_legacy_placeholder_and_swaps_stick_targets_atomically() {
    let db = db();
    let mut ui = Layouts::default().with_native(true);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    new_xbox(&mut ui, &db, &mut page, "Game mix");
    edit(&mut ui, &db, &mut page, "layout.stick.left", "");
    edit(&mut ui, &db, &mut page, "layout.stick.xbox-target", "1");
    edit(
        &mut ui,
        &db,
        &mut page,
        "layout.stick.xbox-adjusted",
        "true",
    );
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let (id, base, patch): (String, String, String) = db
        .query_row(
            "SELECT id,base,patch FROM wdeck_layout_presets WHERE name='Game mix'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(base, GAMEPAD_ID);
    assert!(!patch.contains("xbox"));
    assert!(list(&db, false).unwrap().iter().any(|item| item.id == id));
    let owner = Uuid::new_v4().to_string();
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Game mix");
    let profile = ui.preset(&db, Some(&owner)).unwrap();
    use wdeck_input::StickSide;
    let left = profile.xbox_stick_for_layer(StickSide::Left, false);
    let right = profile.xbox_stick_for_layer(StickSide::Right, false);
    assert_eq!(
        (left.target, right.target),
        (StickSide::Right, StickSide::Left)
    );
    assert!(left.adjusted);
    delete(&db, &id).unwrap();
    assert!(!ui.selected_xbox(&db, &owner).unwrap());
}

#[test]
fn xbox_temporary_draft_cannot_follow_a_different_run() {
    use wdeck_layouts::{BuiltinLayout, LayoutSource};
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default()
        .with_native(true)
        .with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 手柄");
    assert!(field(&page, "layout.temporary_edit").disabled);
    ui.set_xbox_run(&owner, Some(Uuid::new_v4()));
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    ui.set_xbox_run(&owner, Some(Uuid::new_v4()));
    assert_eq!(
        ui.edit(&db, page.revision, "layout.save", "").unwrap_err(),
        LayoutError::Changed
    );
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));

    let run = Uuid::new_v4();
    ui.set_xbox_run(&owner, Some(run));
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.temporary_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    assert_eq!(ui.xbox_temporary_run(&owner), Some(run));
    let writes = db.total_changes();
    for builtin in [BuiltinLayout::Desktop, BuiltinLayout::Xbox] {
        let manual = ui.runtime(&db, Some(&owner), Some(builtin)).unwrap();
        assert_eq!(manual.source, LayoutSource::Manual(builtin));
        assert_eq!(manual.preset, builtin.preset(&db).unwrap());
        let followed = ui.runtime(&db, Some(&owner), None).unwrap();
        assert_eq!(followed.source, LayoutSource::XboxRun(run));
        let summary = ui.summary(&db, Some(&owner)).unwrap();
        assert_eq!(summary.source, followed.source);
        assert!(summary.detail.contains("Xbox 自定义映射"));
        assert_eq!(followed.preset.binding(Button::South), Binding::Disabled);
    }
    assert_eq!(db.total_changes(), writes);
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().binding(Button::South),
        Binding::Disabled
    );
    ui.set_xbox_run(&owner, None);
    ui.set_xbox_run(&owner, Some(run));
    assert_eq!(ui.xbox_temporary_run(&owner), None);
    assert_eq!(
        ui.runtime(&db, Some(&owner), None).unwrap().source,
        LayoutSource::Installation
    );
    assert_eq!(ui.preset(&db, Some(&owner)).unwrap(), expected_xbox(&db));
}

#[test]
fn xbox_stick_reset_repairs_the_shared_axis_target_on_both_layers() {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default()
        .with_native(true)
        .with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 手柄");
    edit(&mut ui, &db, &mut page, "layout.owner_edit", "");
    for fn_layer in [false, true] {
        if fn_layer {
            edit(&mut ui, &db, &mut page, "layout.layer", "");
        }
        edit(&mut ui, &db, &mut page, "layout.stick.left", "");
        edit(&mut ui, &db, &mut page, "layout.stick.xbox-target", "1");
        edit(&mut ui, &db, &mut page, "layout.back", "");
        edit(&mut ui, &db, &mut page, "layout.reset.left", "");
        assert!(page.note.contains("右摇杆"));
        edit(&mut ui, &db, &mut page, "layout.back", "");
        // Cancellation leaves both sources swapped and can be reopened.
        edit(&mut ui, &db, &mut page, "layout.reset.left", "");
        assert!(page.note.contains("右摇杆"));
        edit(&mut ui, &db, &mut page, "layout.reset.confirm", "");
    }
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let profile = ui.preset(&db, Some(&owner)).unwrap();
    for &side in wdeck_input::StickSide::ALL {
        for layer in [false, true] {
            assert_eq!(profile.xbox_stick_for_layer(side, layer).target, side);
        }
    }
}

#[test]
fn xbox_game_override_is_preserved_when_switching_to_a_named_base() {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let mut ui = Layouts::default()
        .with_native(true)
        .with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    new_xbox(&mut ui, &db, &mut page, "Named base");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 手柄");
    edit(&mut ui, &db, &mut page, "layout.owner_edit", "");
    edit(&mut ui, &db, &mut page, "layout.button.South", "");
    edit(&mut ui, &db, &mut page, "layout.binding.disable", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");

    choose(&mut ui, &db, &mut page, "layout.assign", "Named base");
    edit(&mut ui, &db, &mut page, "layout.owner_edit", "");
    edit(&mut ui, &db, &mut page, "layout.save", "");
    choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 游戏覆盖");
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().binding(Button::South),
        Binding::Disabled
    );
}

#[test]
fn ordinary_layout_edits_survive_only_the_same_live_object() {
    let db = db();
    let id = copy(&db, DESKTOP_ID, "Example", false).unwrap();
    let mut ui = Layouts::default();
    let name = "layout.name";
    let keys = "layout.binding.keys";
    for action in ["layout.copy", "layout.rename"] {
        let mut page = ui.open(&db, None).unwrap().page.unwrap();
        edit(&mut ui, &db, &mut page, &format!("layout.more.{id}"), "");
        edit(&mut ui, &db, &mut page, action, "");
        if action == "layout.copy" {
            edit(&mut ui, &db, &mut page, "layout.options", "");
        }
        let fresh = ui.resume(&db, None).unwrap().page.unwrap();
        assert_ne!(page.revision, fresh.revision);
        assert_ne!(field(&page, name).edit_generation, 0);
        assert!(page.preserves_edit(&fresh, name));
        assert!(ui.edit(&db, page.revision, name, "invalid").is_err());
    }

    let install = Uuid::new_v4().to_string();
    let mut global = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut global, "layout.preset.desktop", "");
    edit(&mut ui, &db, &mut global, "layout.button.South", "");
    let refreshed = ui.resume(&db, None).unwrap().page.unwrap();
    assert!(global.preserves_edit(&refreshed, keys));
    assert!(ui.edit(&db, global.revision, keys, "Tab").is_err());
    let mut game = ui.resume(&db, Some(&install)).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut game, "layout.owner_edit", "");
    edit(&mut ui, &db, &mut game, "layout.button.South", "");
    assert_eq!(field(&global, keys).value, field(&game, keys).value);
    assert!(!global.preserves_edit(&game, keys));
    assert!(!global.text_conflict(&game, keys));

    let mut launch = ui.open_launch(&db, &install).unwrap().page.unwrap();
    assert!(!field(&launch, "layout.launch").keep_edit);
    edit(&mut ui, &db, &mut launch, "layout.new", "");
    assert!(!field(&launch, name).keep_edit);
    edit(&mut ui, &db, &mut launch, name, "One-shot");
    edit(&mut ui, &db, &mut launch, "layout.button.South", "");
    assert!(!field(&launch, keys).keep_edit);
}

#[test]
fn full_library_fits_the_wire_with_both_layers() {
    let db = db();
    for i in 0..96 {
        copy(
            &db,
            DESKTOP_ID,
            &format!("{}{:02}", "长".repeat(62), i),
            false,
        )
        .unwrap();
    }
    let mut ui = Layouts::default()
        .with_native(true)
        .with_device(DeviceKind::PocketDs);
    let start = Instant::now();
    let before = db.total_changes();
    let page = ui.open(&db, None).unwrap().page.unwrap();
    let library = page.layout_library.as_ref().unwrap();
    assert_eq!(library.presets.len(), 98);
    assert!(library.presets.iter().all(|p| p.bindings.len() <= 32));
    let bytes = serde_json::to_vec(&page).unwrap().len();
    assert!(bytes < wdeck_protocol::EVENT_LIMIT);
    eprintln!(
        "Full library {bytes} bytes, open and encode {:?}",
        start.elapsed()
    );
    // Simulate a catalog with an exceptionally long title repeated on every
    // preset, without granting the display text authority over the app ID.
    let title = "😀".repeat(65_536);
    let page = ui
        .refresh_applications(&db, [(wdeck_protocol::SYSTEM_MONITOR_ID.into(), title)])
        .unwrap()
        .page
        .unwrap();
    let bytes = serde_json::to_vec(&page).unwrap().len();
    assert!(bytes < wdeck_protocol::EVENT_LIMIT);
    assert!(preview(&page, "desktop", "layout.button.Down")
        .fn_value
        .as_deref()
        .unwrap()
        .ends_with('…'));
    assert_eq!(db.total_changes(), before);
    eprintln!("Full library with long application titles {bytes} bytes");
}

#[test]
fn deleting_the_default_rechecks_game_count_and_preserves_unrelated_choices() {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let other = Uuid::new_v4().to_string();
    let mut ui = Layouts::default().with_native(true);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    new_xbox(&mut ui, &db, &mut page, "我的手柄");
    assert!(list(&db, true)
        .unwrap()
        .iter()
        .all(|p| p.name != "我的手柄"));
    edit(&mut ui, &db, &mut page, "layout.save", "");
    let id = page
        .cursor
        .strip_prefix("layout.preset.")
        .unwrap()
        .to_owned();
    assert_eq!(field(&page, &page.cursor).section, "我的预设");
    let more = format!("layout.more.{id}");
    let set = format!("layout.default.{id}");
    assert_eq!(field(&page, &set).control, Control::Action);
    assert_eq!(field(&page, &more).control, Control::Menu);
    assert_eq!(field(&page, &page.cursor).control, Control::Link);
    assert!(edit(&mut ui, &db, &mut page, &set, "").default_changed);
    let Control::Choice { items, index } = &field(&page, "layout.assign").control else {
        panic!()
    };
    assert_eq!(items[*index], "我的手柄");
    assert!(page.field(&set).is_none());
    assert_eq!(
        ui.home_runtime(&db).unwrap().preset.mode,
        OutputMode::MappedXbox
    );
    assert_eq!(
        ui.preset(&db, None).unwrap().mode,
        OutputMode::KeyboardMouse
    );
    assert_eq!(
        ui.runtime(&db, Some(&owner), None).unwrap().source,
        wdeck_layouts::LayoutSource::Default
    );
    assert!(ui.selected_xbox(&db, &owner).unwrap());
    choose(&mut ui, &db, &mut page, "layout.assign", "桌面键鼠");
    assert!(page.field(&set).is_some());
    assert!(!ui.selected_xbox(&db, &owner).unwrap());
    choose(&mut ui, &db, &mut page, "layout.assign", "我的手柄");
    let mut game = ui.open(&db, Some(&other)).unwrap().page.unwrap();
    choose(&mut ui, &db, &mut game, "layout.assign", "Xbox 手柄");
    page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    assert_eq!(field(&page, "layout.library").control, Control::Jump);
    assert_eq!(field(&page, "layout.owner_edit").control, Control::Link);
    edit(&mut ui, &db, &mut page, "layout.library", "");
    edit(&mut ui, &db, &mut page, &more, "");
    assert_eq!(field(&page, "layout.copy").control, Control::Link);
    assert_eq!(field(&page, "layout.rename").control, Control::Action);
    assert_eq!(field(&page, "layout.delete").control, Control::Action);
    assert_eq!(
        page.fields
            .iter()
            .map(|f| f.key.as_str())
            .collect::<Vec<_>>(),
        [
            "layout.copy",
            "layout.rename",
            "layout.delete",
            "layout.back"
        ]
    );
    edit(&mut ui, &db, &mut page, "layout.rename", "");
    assert!(!edit(&mut ui, &db, &mut page, "layout.name", "更名").default_changed);
    assert_eq!(field(&page, &format!("layout.preset.{id}")).label, "更名");
    edit(&mut ui, &db, &mut page, &more, "");
    edit(&mut ui, &db, &mut page, "layout.delete", "");
    assert!(page.note.contains("0 个游戏") && page.note.contains("桌面键鼠"));
    assert_eq!(page.cursor, "layout.back");
    let mut second = Layouts::default().with_native(true);
    let mut target = second.open(&db, Some(&owner)).unwrap().page.unwrap();
    choose(&mut second, &db, &mut target, "layout.assign", "更名");
    assert_eq!(
        ui.edit(&db, page.revision, "layout.delete", "")
            .unwrap_err(),
        LayoutError::Changed
    );
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.delete", "");
    assert!(page.note.contains("1 个游戏"));
    assert!(edit(&mut ui, &db, &mut page, "layout.delete", "").default_changed);
    assert_eq!(page.cursor, "layout.preset.desktop");
    assert!(page.field(&more).is_none());
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert_eq!(page.id, "layout.main");
    let reopened = Layouts::default().with_native(true);
    assert_eq!(
        reopened.home_runtime(&db).unwrap().preset.mode,
        OutputMode::KeyboardMouse
    );
    assert_eq!(
        reopened.runtime(&db, Some(&owner), None).unwrap().source,
        wdeck_layouts::LayoutSource::Default
    );
    assert!(reopened.selected_xbox(&db, &other).unwrap());
    assert!(!reopened.needs_choice(&db, &owner).unwrap());
}

#[test]
fn named_copy_can_be_cancelled_and_keeps_its_own_bindings_and_directions() {
    let db = db();
    let mut ui = Layouts::default().with_device(DeviceKind::PocketDs);
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    for key in [
        "layout.preset.desktop",
        "layout.layer",
        "layout.button.Up",
        "layout.binding.disable",
        "layout.options",
        "layout.directions",
    ] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    edit(
        &mut ui,
        &db,
        &mut page,
        "layout.directions.enabled",
        "false",
    );
    for key in ["layout.back", "layout.back", "layout.save"] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    let key = page.cursor.clone();
    let source = key.strip_prefix("layout.preset.").unwrap();
    let more = format!("layout.more.{source}");
    assert_eq!(
        preview(&page, source, "layout.button.Up")
            .fn_value
            .as_deref(),
        Some("禁用")
    );
    let before = db.total_changes();
    for key in [&*more, "layout.copy", "layout.options"] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    assert!(ui
        .edit(&db, page.revision, "layout.name", "桌面键鼠 副本")
        .is_err());
    edit(&mut ui, &db, &mut page, "layout.name", "取消的草稿");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    edit(&mut ui, &db, &mut page, "layout.back", "");
    assert_eq!(db.total_changes(), before);
    for key in [&*more, "layout.copy", "layout.save"] {
        edit(&mut ui, &db, &mut page, key, "");
    }
    let new = page
        .cursor
        .strip_prefix("layout.preset.")
        .unwrap()
        .to_owned();
    assert_ne!(new, source);
    edit(
        &mut ui,
        &db,
        &mut page,
        &format!("layout.default.{new}"),
        "",
    );
    for field in [
        &*key,
        "layout.layer",
        "layout.reset.Up",
        "layout.reset.confirm",
        "layout.save",
        &more,
        "layout.delete",
        "layout.delete",
    ] {
        edit(&mut ui, &db, &mut page, field, "");
    }
    let runtime = ui.home_runtime(&db).unwrap();
    assert!(runtime.directions.is_empty());
    assert_eq!(runtime.preset.fn_bindings[&Button::Up], Binding::Disabled);
    assert_eq!(
        runtime.preset.fn_bindings[&Button::Down],
        Binding::SwitchApplication {
            id: wdeck_protocol::SYSTEM_MONITOR_ID.into()
        }
    );
    assert_eq!(
        list(&db, false)
            .unwrap()
            .iter()
            .find(|p| p.id == new)
            .unwrap()
            .base
            .as_deref(),
        Some(DESKTOP_ID)
    );
}

#[test]
fn only_live_default_changes_refresh_home() {
    let db = db();
    let mut ui = Layouts::default();
    let mut page = ui.open(&db, None).unwrap().page.unwrap();
    edit(&mut ui, &db, &mut page, "layout.preset.desktop", "");
    assert!(!edit(&mut ui, &db, &mut page, "layout.save", "").default_changed);
    let key = page.cursor.clone();
    assert!(
        edit(
            &mut ui,
            &db,
            &mut page,
            &key.replace("preset", "default"),
            ""
        )
        .default_changed
    );
    edit(&mut ui, &db, &mut page, &key, "");
    assert!(!edit(&mut ui, &db, &mut page, "layout.save", "").default_changed);
    for k in [
        &*key,
        "layout.layer",
        "layout.button.Up",
        "layout.binding.disable",
    ] {
        edit(&mut ui, &db, &mut page, k, "");
    }
    assert!(edit(&mut ui, &db, &mut page, "layout.save", "").default_changed);
    assert!(!edit(&mut ui, &db, &mut page, "mouse.left", "1200").default_changed);
    assert_eq!(
        ui.home_runtime(&db).unwrap().preset.fn_bindings[&Button::Up],
        Binding::Disabled
    );
}

#[test]
fn a_broken_default_cannot_be_accepted_as_a_first_launch_choice() {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    let id = copy(&db, wdeck_layouts::XBOX_ID, "损坏手柄", false).unwrap();
    associate(&db, None, Some(&id), false).unwrap();
    let mut ui = Layouts::default().with_native(true);
    let armed = ui.open_launch(&db, &owner).unwrap().page.unwrap();
    db.execute(
        "UPDATE wdeck_layout_xbox_presets_v1 SET patch='bad' WHERE preset=?1",
        [&id],
    )
    .unwrap();
    let before = db.total_changes();
    let mut second = Layouts::default().with_native(true);
    let mut page = second.open_launch(&db, &owner).unwrap().page.unwrap();
    assert!(field(&page, "layout.launch").disabled);
    assert!(second
        .edit(&db, page.revision, "layout.launch", "")
        .is_err());
    assert!(ui.edit(&db, armed.revision, "layout.launch", "").is_err());
    assert!(ui.needs_choice(&db, &owner).unwrap());
    assert_eq!(db.total_changes(), before);
    assert_eq!(ui.preset(&db, Some(&owner)), Err(LayoutError::Database));
    assert_eq!(
        ui.preset(&db, None).unwrap().mode,
        OutputMode::KeyboardMouse
    );
    choose(&mut second, &db, &mut page, "layout.pick", "桌面键鼠");
    assert!(!field(&page, "layout.launch").disabled);
    assert_eq!(
        edit(&mut second, &db, &mut page, "layout.launch", "")
            .launch
            .as_deref(),
        Some(owner.as_str())
    );
    assert_eq!(
        ui.preset(&db, Some(&owner)).unwrap().mode,
        OutputMode::KeyboardMouse
    );
}

#[test]
fn invalid_presets_do_not_block_defaults_speed_or_game_reselection() {
    for broken_xbox in [true, false] {
        let db = db();
        let id = copy(
            &db,
            if broken_xbox {
                wdeck_layouts::XBOX_ID
            } else {
                DESKTOP_ID
            },
            "损坏",
            false,
        )
        .unwrap();
        let game = Uuid::new_v4().to_string();
        let mut ui = Layouts::default().with_native(true);
        let mut page = ui.open(&db, Some(&game)).unwrap().page.unwrap();
        choose(&mut ui, &db, &mut page, "layout.assign", "损坏");
        associate(&db, None, Some(&id), false).unwrap();
        if broken_xbox {
            db.execute(
                "UPDATE wdeck_layout_xbox_presets_v1 SET patch='bad' WHERE preset=?1",
                [&id],
            )
            .unwrap();
        } else {
            db.execute("UPDATE wdeck_layout_presets SET base=id WHERE id=?1", [&id])
                .unwrap();
        }
        let before = db.total_changes();
        let mut page = ui.open(&db, None).unwrap().page.unwrap();
        assert!(page.field(&format!("layout.preset.{id}")).is_none());
        assert_eq!(page.cursor, "layout.defaults");
        assert_eq!(page.layout_library.as_ref().unwrap().presets.len(), 2);
        assert!(field(&page, "layout.defaults").detail.contains("不可用"));
        assert_eq!(db.total_changes(), before);
        edit(&mut ui, &db, &mut page, "mouse.left", "1250");
        assert_eq!(
            db.query_row(
                "SELECT preset FROM wdeck_layout_default WHERE id=1",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            id
        );
        let mut page = ui.open(&db, Some(&game)).unwrap().page.unwrap();
        let Control::Choice { items, index } = &field(&page, "layout.assign").control else {
            panic!()
        };
        assert!(items[*index].contains("不可用"));
        assert!(items
            .iter()
            .all(|item| item != "跟随默认布局" && item != "损坏"));
        assert!(ui
            .edit(&db, page.revision, "layout.assign", &index.to_string())
            .is_err());
        choose(&mut ui, &db, &mut page, "layout.assign", "桌面键鼠");
        assert_eq!(ui.preset(&db, Some(&game)).unwrap().left_stick.speed, 1250.);
        edit(&mut ui, &db, &mut page, "layout.library", "");
        choose(&mut ui, &db, &mut page, "layout.assign", "Xbox 手柄");
        assert_eq!(
            ui.home_runtime(&db).unwrap().preset.mode,
            OutputMode::MappedXbox
        );
        assert_eq!(
            ui.preset(&db, Some(&game)).unwrap().mode,
            OutputMode::KeyboardMouse
        );
        assert_eq!(
            db.query_row(
                "SELECT name FROM wdeck_layout_presets WHERE id=?1",
                [&id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "损坏"
        );
    }
}
