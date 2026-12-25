use rusqlite::{params, Connection};
use uuid::Uuid;
use wdeck_input::{Preset, StickConfig, StickMode};
use wdeck_layouts::{associate, install_schema, preset, LayoutPatch, Layouts, DESKTOP_ID};
use wdeck_protocol::Page;

fn legacy_database() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE wdeck_layout_presets (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            name_key TEXT NOT NULL UNIQUE,
            base TEXT NOT NULL,
            patch TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE wdeck_layout_owners (
            owner TEXT PRIMARY KEY,
            preset TEXT,
            patches TEXT NOT NULL DEFAULT '{}',
            revision INTEGER NOT NULL DEFAULT 1
        );",
    )
    .unwrap();
    db
}

fn seed(db: &Connection, id: &str, base: &str, patch: LayoutPatch) {
    db.execute(
        "INSERT INTO wdeck_layout_presets(id,name,name_key,base,patch) VALUES(?1,?1,?1,?2,?3)",
        params![id, base, serde_json::to_string(&patch).unwrap()],
    )
    .unwrap();
}

fn mouse(speed: f32, deadzone: f32) -> StickConfig {
    StickConfig {
        speed,
        deadzone,
        ..StickConfig::for_mode(StickMode::Mouse)
    }
}

fn activate(db: &Connection, id: &str) -> Preset {
    associate(db, None, Some(id), false).unwrap();
    preset(db, None).unwrap()
}

#[test]
fn legacy_speeds_follow_the_ancestor_chain_without_changing_stick_shape() {
    let db = legacy_database();
    let scroll = StickConfig {
        speed: 12.0,
        ..StickConfig::for_mode(StickMode::Scroll)
    };
    seed(
        &db,
        "vn",
        DESKTOP_ID,
        LayoutPatch {
            left_stick: Some(mouse(400.0, 0.14)),
            right_stick: Some(scroll),
            ..LayoutPatch::default()
        },
    );
    seed(&db, "vn-copy", "vn", LayoutPatch::default());
    seed(
        &db,
        "custom",
        DESKTOP_ID,
        LayoutPatch {
            left_stick: Some(mouse(250.0, 0.2)),
            ..LayoutPatch::default()
        },
    );
    seed(
        &db,
        "small",
        "custom",
        LayoutPatch {
            left_stick: Some(mouse(17.0, 0.25)),
            right_stick: Some(mouse(647.0, 0.19)),
            ..LayoutPatch::default()
        },
    );
    seed(&db, "derived", "small", LayoutPatch::default());
    seed(
        &db,
        "default-speed",
        DESKTOP_ID,
        LayoutPatch {
            left_stick: Some(mouse(1000.0, 0.18)),
            ..LayoutPatch::default()
        },
    );

    install_schema(&db).unwrap();
    assert_eq!(activate(&db, "custom").left_stick, mouse(250.0, 0.2));
    assert_eq!(activate(&db, "custom").right_stick.speed, 1000.0);
    for id in ["vn", "vn-copy"] {
        let layout = activate(&db, id);
        assert_eq!(layout.left_stick.speed, 400.0);
        assert_eq!(layout.right_stick, scroll);
    }
    for id in ["small", "derived"] {
        let layout = activate(&db, id);
        assert_eq!(layout.left_stick, mouse(17.0, 0.25));
        assert_eq!(layout.right_stick, mouse(647.0, 0.19));
    }
    let mut ui = Layouts::default();
    let page = ui.open_sensitivity(&db).unwrap().page.unwrap();
    ui.edit(&db, page.revision, "mouse.left", "1550").unwrap();
    assert_eq!(
        activate(&db, "default-speed").left_stick,
        mouse(1550.0, 0.18)
    );
}

fn edit(ui: &mut Layouts, db: &Connection, page: Page, key: &str, value: &str) -> Page {
    ui.edit(db, page.revision, key, value)
        .unwrap()
        .page
        .unwrap()
}

#[test]
fn following_global_does_not_migrate_again_and_legacy_owner_json_is_preserved() {
    let db = legacy_database();
    seed(
        &db,
        "custom",
        DESKTOP_ID,
        LayoutPatch {
            left_stick: Some(mouse(250.0, 0.24)),
            ..LayoutPatch::default()
        },
    );
    let owner = Uuid::new_v4().to_string();
    let owner_data = serde_json::json!({
        "keyboard": LayoutPatch {
            left_stick: Some(mouse(23.0, 0.27)),
            ..LayoutPatch::default()
        }
    })
    .to_string();
    db.execute(
        "INSERT INTO wdeck_layout_owners(owner,preset,patches) VALUES(?1,'custom',?2)",
        params![owner, owner_data],
    )
    .unwrap();

    install_schema(&db).unwrap();
    assert_eq!(
        preset(&db, Some(&owner)).unwrap().left_stick,
        mouse(250.0, 0.27)
    );
    let mut ui = Layouts::default();
    let page = ui.open_sensitivity(&db).unwrap().page.unwrap();
    edit(&mut ui, &db, page, "mouse.left", "1550");
    ui.back(&db).unwrap();
    let page = ui.open(&db, None).unwrap().page.unwrap();
    let page = edit(&mut ui, &db, page, "layout.library", "");
    let page = edit(&mut ui, &db, page, "layout.preset.custom", "");
    let page = edit(&mut ui, &db, page, "layout.speed", "");
    edit(&mut ui, &db, page, "mouse.inherit", "true");

    install_schema(&db).unwrap();
    assert_eq!(
        preset(&db, Some(&owner)).unwrap().left_stick,
        mouse(1550.0, 0.27)
    );
    let still_stored: String = db
        .query_row(
            "SELECT patches FROM wdeck_layout_owners WHERE owner=?1",
            [&owner],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(still_stored, owner_data);
}

#[test]
fn failed_conversion_rolls_back_table_creation_so_a_retry_can_migrate() {
    let db = legacy_database();
    seed(
        &db,
        "custom",
        "missing",
        LayoutPatch {
            left_stick: Some(mouse(250.0, 0.14)),
            ..LayoutPatch::default()
        },
    );
    assert!(install_schema(&db).is_err());
    let created: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='wdeck_layout_mouse')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!created);
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id='custom'",
        [DESKTOP_ID],
    )
    .unwrap();
    install_schema(&db).unwrap();
    assert_eq!(activate(&db, "custom").left_stick.speed, 250.0);
}
