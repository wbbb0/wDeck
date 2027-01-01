//! Copy this file unchanged to tests/legacy_shortcuts.rs in the last pre-shortcut
//! checkout and build with cargo test --locked -p wdeck-layouts --test legacy_shortcuts --no-run.
//! Pass the test executable to the new checkout via WDECK_LEGACY_LAYOUT_TEST.
use rusqlite::Connection;
use wdeck_input::{Binding, Button, Key, Preset};
use wdeck_layouts::{
    associate, copy, install_schema, preset_with_gamepad, rename, Layouts, DESKTOP_ID, GAMEPAD_ID,
};

fn database() -> Connection {
    let db = Connection::open(std::env::var_os("WDECK_LAYOUT_TEST_DB").unwrap()).unwrap();
    db.execute_batch("PRAGMA trusted_schema=OFF;").unwrap();
    install_schema(&db).unwrap();
    assert!(!Preset::desktop().fn_bindings.contains_key(&Button::Down));
    db
}

fn edit(db: &Connection, owner: &str, steps: &[(&str, &str)]) {
    let mut ui = Layouts::new(true).with_native(true);
    let mut page = ui.open(db, Some(owner)).unwrap().page.unwrap();
    for &(key, value) in steps {
        page = ui
            .edit(db, page.revision, key, value)
            .unwrap_or_else(|e| panic!("{key}: {e}"))
            .page
            .unwrap();
    }
}

#[test]
fn seed() {
    let db = database();
    let owner = std::env::var("WDECK_LAYOUT_TEST_OWNER").unwrap();
    let parent = copy(&db, DESKTOP_ID, "Legacy", false).unwrap();
    let pad = copy(&db, GAMEPAD_ID, "Pad", true).unwrap();
    associate(&db, Some(&owner), Some(&parent), false).unwrap();
    edit(
        &db,
        &owner,
        &[
            ("layout.library", ""),
            (&format!("layout.preset.{parent}"), ""),
            ("layout.edit", ""),
            ("layout.button.Down", ""),
            ("layout.binding.keys", "Tab"),
            ("layout.save", ""),
        ],
    );
    let layout = preset_with_gamepad(&db, Some(&owner), false).unwrap();
    assert_eq!(
        layout.binding_for_layer(Button::Down, true),
        Binding::Key { key: Key::Tab }
    );
    assert!(!pad.is_empty());
    for name in ["Automatic", "Explicit"] {
        let id = copy(&db, DESKTOP_ID, name, false).unwrap();
        edit(
            &db,
            &owner,
            &[
                ("layout.library", ""),
                (&format!("layout.preset.{id}"), ""),
                ("layout.edit", ""),
                ("layout.button.Down", ""),
                ("layout.binding.keys", "Space"),
                ("layout.save", ""),
            ],
        );
    }
}

#[test]
fn revisit() {
    let db = database();
    let owner = std::env::var("WDECK_LAYOUT_TEST_OWNER").unwrap();
    let named = |name: &str| {
        db.query_row(
            "SELECT id FROM wdeck_layout_presets WHERE name=?1",
            [name],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let parent = named("Legacy");
    let pad = named("Pad");
    let layout = preset_with_gamepad(&db, Some(&owner), false).unwrap();
    assert_eq!(
        layout.binding_for_layer(Button::Down, true),
        Binding::Key { key: Key::Tab }
    );
    assert_eq!(layout.binding(Button::West), Binding::Disabled);
    assert_eq!(
        layout.binding_for_layer(Button::Right, true),
        Binding::Disabled
    );
    assert_eq!(layout.binding(Button::East), Binding::Disabled);
    rename(&db, &parent, "Renamed").unwrap();
    edit(
        &db,
        &owner,
        &[
            ("layout.library", ""),
            (&format!("layout.preset.{parent}"), ""),
            ("layout.edit", ""),
            ("layout.button.West", ""),
            ("layout.binding.keys", "Space"),
            ("layout.save", ""),
        ],
    );
    edit(
        &db,
        &owner,
        &[
            ("layout.owner_edit", ""),
            ("layout.button.North", ""),
            ("layout.binding.keys", "Enter"),
            ("layout.save", ""),
        ],
    );
    associate(&db, Some(&owner), Some(&pad), true).unwrap();
    let layout = preset_with_gamepad(&db, Some(&owner), true).unwrap();
    assert!(!layout.fn_bindings.contains_key(&Button::Down));
    assert_eq!(layout.fn_bindings[&Button::Up], Binding::Disabled);
    associate(&db, Some(&owner), Some(&parent), false).unwrap();

    for name in ["Automatic", "Explicit"] {
        let id = named(name);
        edit(
            &db,
            &owner,
            &[
                ("layout.library", ""),
                (&format!("layout.preset.{id}"), ""),
                ("layout.edit", ""),
                ("layout.button.Down", ""),
                ("layout.binding.inherit", ""),
                ("layout.save", ""),
            ],
        );
    }
    let xbox_owner = std::env::var("WDECK_LAYOUT_TEST_XBOX").unwrap();
    let xbox = Layouts::new(false)
        .with_native(true)
        .preset(&db, Some(&xbox_owner))
        .unwrap();
    assert_eq!(xbox.binding(Button::South), Binding::Disabled);
    assert_eq!(xbox.binding(Button::North), Binding::Disabled);
    edit(
        &db,
        &xbox_owner,
        &[
            ("layout.owner_edit", ""),
            ("layout.button.South", ""),
            ("layout.binding.pad.West", ""),
            ("layout.save", ""),
        ],
    );
}
