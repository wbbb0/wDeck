//! Build unchanged as tests/legacy_directions.rs in the last pre-editor checkout.
//! Pass that executable to the new checkout as WDECK_LEGACY_DIRECTION_TEST.
use rusqlite::Connection;
use wdeck_input::{Binding, Button};
use wdeck_layouts::{
    associate, copy, install_schema, preset_with_gamepad, rename, LayoutPatch, Layouts, DESKTOP_ID,
    GAMEPAD_ID,
};

fn database() -> Connection {
    let db = Connection::open(std::env::var_os("WDECK_LAYOUT_TEST_DB").unwrap()).unwrap();
    db.execute_batch("PRAGMA trusted_schema=OFF").unwrap();
    install_schema(&db).unwrap();
    db
}

#[test]
fn seed() {
    let db = database();
    let owner = std::env::var("WDECK_LAYOUT_TEST_OWNER").unwrap();
    let desktop = copy(&db, DESKTOP_ID, "Legacy", false).unwrap();
    copy(&db, GAMEPAD_ID, "Pad", true).unwrap();
    copy(&db, "xbox", "Managed", true).unwrap();
    associate(&db, Some(&owner), Some(&desktop), false).unwrap();
}

#[test]
fn revisit() {
    let db = database();
    let owner = std::env::var("WDECK_LAYOUT_TEST_OWNER").unwrap();
    // Read the new owner's actual effective layout through the old public API.
    preset_with_gamepad(&db, Some(&owner), false).unwrap();
    let mut statement = db
        .prepare("SELECT id,name,patch FROM wdeck_layout_presets ORDER BY name")
        .unwrap();
    let rows: Vec<(String, String, String)> = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (id, name, json) in rows {
        let old_patch: LayoutPatch = serde_json::from_str(&json).unwrap();
        assert!(serde_json::to_value(&old_patch)
            .unwrap()
            .get("directions")
            .is_none());
        let mut ui = Layouts::new(true).with_native(true);
        let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
        for key in [
            "layout.library".to_string(),
            format!("layout.preset.{id}"),
            "layout.edit".into(),
            "layout.button.West".into(),
            "layout.binding.disable".into(),
            "layout.save".into(),
        ] {
            page = ui
                .edit(&db, page.revision, &key, "")
                .unwrap_or_else(|e| panic!("{name}: {key}: {e}"))
                .page
                .unwrap();
        }
        rename(&db, &id, &format!("Edited {name}")).unwrap();
        copy(&db, &id, &format!("Old copied {name}"), true).unwrap();
    }
    let mut ui = Layouts::new(false);
    let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    for key in [
        "layout.owner_edit",
        "layout.button.North",
        "layout.binding.disable",
        "layout.save",
    ] {
        page = ui.edit(&db, page.revision, key, "").unwrap().page.unwrap();
    }
    assert_eq!(
        preset_with_gamepad(&db, Some(&owner), false)
            .unwrap()
            .binding(Button::North),
        Binding::Disabled
    );
}

fn save_owner() -> (Connection, String) {
    let db = database();
    let owner = std::env::var("WDECK_LAYOUT_TEST_EDIT_OWNER").unwrap();
    let mut ui = Layouts::new(true).with_native(true);
    let mut page = ui.open(&db, Some(&owner)).unwrap().page.unwrap();
    page = ui
        .edit(&db, page.revision, "layout.owner_edit", "")
        .unwrap()
        .page
        .unwrap();
    if std::env::var_os("WDECK_LAYOUT_TEST_CLEAR").is_some() {
        for key in ["layout.button.West", "layout.binding.inherit"] {
            page = ui.edit(&db, page.revision, key, "").unwrap().page.unwrap();
        }
    }
    ui.edit(&db, page.revision, "layout.save", "").unwrap();
    (db, owner)
}

#[test]
fn xbox_save() {
    let (db, owner) = save_owner();
    let carriers: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM wdeck_layout_xbox_patches_v1 WHERE owner=?1",
            [&owner],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        carriers, 0,
        "old editor must actually remove the empty legacy carrier"
    );
}

#[test]
fn keyboard_save() {
    let (db, owner) = save_owner();
    preset_with_gamepad(&db, Some(&owner), false).unwrap();
}
