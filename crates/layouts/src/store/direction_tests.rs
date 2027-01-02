use super::*;
use wdeck_input::{Key, SystemAction};

fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA trusted_schema=OFF").unwrap();
    install_schema(&db).unwrap();
    install_schema(&db).unwrap();
    db
}

fn table(id: &str) -> Vec<DirectionBinding> {
    vec![DirectionBinding {
        sequence: vec![Button::Up, Button::Down],
        binding: Binding::SwitchApplication { id: id.into() },
    }]
}

fn patch(table: Vec<DirectionBinding>) -> LayoutPatch {
    LayoutPatch {
        directions: Some(table),
        ..LayoutPatch::default()
    }
}

#[test]
fn defaults_and_action_names_share_the_allowed_actions() {
    let defaults = default_directions();
    assert_eq!(defaults.len(), 6);
    validate_directions(&defaults).unwrap();
    for row in defaults {
        let Binding::System { action } = row.binding else {
            panic!()
        };
        assert!(direction_title(action).is_some());
    }
    assert_eq!(direction_title(SystemAction::Screenshot), None);
    assert_eq!(
        direction_title(SystemAction::SwitchApplication {
            version: 1,
            index: 0
        }),
        Some("切换应用")
    );
}

#[test]
fn full_table_validation_rejects_ambiguous_sequences_and_unsafe_actions() {
    assert!(validate_directions(&[]).is_ok());
    assert!(validate_directions(&table("test.desktop")).is_ok());
    for steps in [
        vec![],
        vec![Button::Up],
        vec![Button::Up; 7],
        vec![Button::Up, Button::South],
    ] {
        let mut rows = table("test.desktop");
        rows[0].sequence = steps;
        assert_eq!(validate_directions(&rows), Err(LayoutError::InvalidBinding));
    }
    let mut rows = table("test.desktop");
    rows.push(rows[0].clone());
    assert!(validate_directions(&rows).is_err());
    rows[1].sequence.push(Button::Left);
    assert!(validate_directions(&rows).is_err());
    rows.swap(0, 1);
    assert!(validate_directions(&rows).is_err());
    assert!(validate_directions(&vec![table("test.desktop")[0].clone(); 9]).is_err());
    for binding in [
        Binding::Disabled,
        Binding::Key { key: Key::Enter },
        Binding::System {
            action: SystemAction::Screenshot,
        },
        Binding::System {
            action: SystemAction::VolumeUp,
        },
        Binding::System {
            action: SystemAction::SwitchApplication {
                version: 1,
                index: 0,
            },
        },
        Binding::SwitchApplication {
            id: "../app".into(),
        },
        Binding::SwitchApplication { id: String::new() },
    ] {
        let mut rows = table("test.desktop");
        rows[0].binding = binding;
        assert!(validate_directions(&rows).is_err());
        assert!(patch(rows).apply(Preset::desktop()).is_err());
    }
}

#[test]
fn whole_table_inheritance_explicit_close_and_reset_are_distinct() -> Result<()> {
    let db = db();
    for base in [DESKTOP_ID, GAMEPAD_ID, XBOX_ID] {
        let inherited = resolve(&db, base)?.0;
        assert_eq!(inherited.directions, default_directions());
        let named = create(
            &db,
            base,
            &format!("Parent {base}"),
            true,
            Some(&patch(table("first.desktop"))),
        )?;
        let child = copy(&db, &named, &format!("Child {base}"), true)?;
        assert_eq!(resolve(&db, &child)?.0.directions, table("first.desktop"));
        put_preset_patch(&db, &child, patch(vec![]), 1, true)?;
        assert!(resolve(&db, &child)?.0.directions.is_empty());
        put_preset_patch(&db, &named, patch(table("second.desktop")), 1, true)?;
        assert!(resolve(&db, &child)?.0.directions.is_empty());
        put_preset_patch(&db, &child, LayoutPatch::default(), 2, true)?;
        assert_eq!(resolve(&db, &child)?.0.directions, table("second.desktop"));
        assert_eq!(resolve(&db, base)?.0.directions, default_directions());
    }
    Ok(())
}

#[test]
fn owner_and_xbox_bases_keep_independent_tables_across_selections() -> Result<()> {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    put_owner_patch(
        &db,
        &owner,
        OutputMode::KeyboardMouse,
        patch(table("mouse.desktop")),
        0,
        true,
    )?;
    associate(&db, Some(&owner), Some(GAMEPAD_ID), true)?;
    put_owner_patch(
        &db,
        &owner,
        OutputMode::Gamepad,
        patch(vec![]),
        owner_row(&db, &owner)?.revision,
        true,
    )?;
    assert!(configured(&db, Some(&owner), true)?
        .1
        .preset
        .directions
        .is_empty());
    associate(&db, Some(&owner), Some(DESKTOP_ID), true)?;
    assert_eq!(
        configured(&db, Some(&owner), true)?.1.preset.directions,
        table("mouse.desktop")
    );
    let other = Uuid::new_v4().to_string();
    assert_eq!(
        configured(&db, Some(&other), true)?.1.preset.directions,
        default_directions()
    );
    xbox::select(&db, &owner, XBOX_ID)?;
    xbox::save_game_override(
        &db,
        &owner,
        patch(table("xbox.desktop")),
        owner_row(&db, &owner)?.revision,
    )?;
    assert_eq!(
        xbox::configured(&db, &owner)?.preset.directions,
        table("xbox.desktop")
    );
    let custom = copy(&db, XBOX_ID, "Other Xbox", true)?;
    xbox::select(&db, &owner, &custom)?;
    assert_eq!(
        xbox::configured(&db, &owner)?.preset.directions,
        default_directions()
    );
    xbox::save_game_override(&db, &owner, patch(vec![]), owner_row(&db, &owner)?.revision)?;
    xbox::select(&db, &owner, xbox::GAME_XBOX_ID)?;
    assert_eq!(
        xbox::configured(&db, &owner)?.preset.directions,
        table("xbox.desktop")
    );
    xbox::select(&db, &owner, &custom)?;
    assert!(xbox::configured(&db, &owner)?.preset.directions.is_empty());
    Ok(())
}

#[test]
fn temporary_application_is_pure_and_does_not_change_any_saved_layer() -> Result<()> {
    let db = db();
    let id = create(
        &db,
        DESKTOP_ID,
        "Saved",
        false,
        Some(&patch(table("saved.desktop"))),
    )?;
    let saved = resolve(&db, &id)?.0;
    assert!(saved.clone().apply(&patch(vec![]))?.directions.is_empty());
    assert_eq!(
        saved
            .clone()
            .apply(&patch(table("temporary.desktop")))?
            .directions,
        table("temporary.desktop")
    );
    assert_eq!(
        saved.clone().apply(&LayoutPatch::default())?.directions,
        saved.directions
    );
    assert_eq!(resolve(&db, &id)?.0.directions, saved.directions);
    Ok(())
}

#[test]
fn companion_is_separate_from_old_json_and_actions_and_saves_atomically() -> Result<()> {
    let db = db();
    let mut original = patch(table("direction.desktop"));
    original.bindings.insert(
        Button::South,
        Binding::SwitchApplication {
            id: "button.desktop".into(),
        },
    );
    let id = create(&db, DESKTOP_ID, "Original", false, Some(&original))?;
    assert_eq!(row(&db, &id)?.patch, original);
    assert_eq!(raw_row(&db, &id)?.patch.directions, None);
    let json: String = db.query_row(
        "SELECT patch FROM wdeck_layout_presets WHERE id=?1",
        [&id],
        |r| r.get(0),
    )?;
    assert!(!json.contains("direction.desktop"));
    assert!(!json.contains("button.desktop"));
    db.execute_batch("CREATE TRIGGER reject_direction BEFORE INSERT ON wdeck_layout_directions_v1 BEGIN SELECT RAISE(ABORT,'reject'); END;")?;
    assert_eq!(
        put_preset_patch(&db, &id, patch(vec![]), 1, false),
        Err(LayoutError::Database)
    );
    assert_eq!(row(&db, &id)?.patch, original);
    assert_eq!(row(&db, &id)?.revision, 1);
    assert_eq!(
        put_preset_patch(&db, &id, patch(vec![]), 0, false),
        Err(LayoutError::Changed)
    );
    assert_eq!(row(&db, &id)?.patch, original);
    Ok(())
}

#[test]
fn old_unrelated_edits_and_base_round_trips_keep_the_table_but_deletion_does_not() -> Result<()> {
    let db = db();
    let id = create(
        &db,
        DESKTOP_ID,
        "Rename",
        false,
        Some(&patch(table("keep.desktop"))),
    )?;
    rename(&db, &id, "Renamed")?;
    db.execute(
        "UPDATE wdeck_layout_presets SET patch='{}',base=?2,revision=revision+1 WHERE id=?1",
        params![id, GAMEPAD_ID],
    )?;
    assert_eq!(resolve(&db, &id)?.0.directions, default_directions());
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?2,revision=revision+1 WHERE id=?1",
        params![id, DESKTOP_ID],
    )?;
    assert_eq!(resolve(&db, &id)?.0.directions, table("keep.desktop"));
    db.execute("DELETE FROM wdeck_layout_presets WHERE id=?1", [&id])?;
    db.execute("INSERT INTO wdeck_layout_presets(id,name,name_key,base,patch) VALUES(?1,'Reused','reused',?2,'{}')", params![id, DESKTOP_ID])?;
    assert_eq!(resolve(&db, &id)?.0.directions, default_directions());
    Ok(())
}

#[test]
fn missing_application_retention_uses_stable_ids_even_when_rows_move() {
    let old = patch(default_directions());
    let mut rows = table("missing.desktop");
    rows.push(DirectionBinding {
        sequence: vec![Button::Left, Button::Right],
        binding: Binding::SwitchApplication {
            id: "second.desktop".into(),
        },
    });
    let prior = patch(rows.clone());
    rows.swap(0, 1);
    rows[1].sequence = vec![Button::Down, Button::Up];
    assert!(patch(rows.clone()).new_applications_available(&prior, |_| false));
    assert!(!patch(rows.clone()).new_applications_available(&old, |_| false));
    rows[0].binding = Binding::SwitchApplication {
        id: "new.desktop".into(),
    };
    assert!(!patch(rows.clone()).new_applications_available(&prior, |_| false));
    assert!(patch(rows).new_applications_available(&prior, |id| id == "new.desktop"));
}

#[test]
fn deleting_an_owner_or_xbox_base_retires_its_companion_scope() -> Result<()> {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    put_owner_patch(
        &db,
        &owner,
        OutputMode::KeyboardMouse,
        patch(vec![]),
        0,
        true,
    )?;
    let base = copy(&db, XBOX_ID, "Disposable base", true)?;
    xbox::select(&db, &owner, &base)?;
    xbox::save_game_override(
        &db,
        &owner,
        patch(table("old.desktop")),
        owner_row(&db, &owner)?.revision,
    )?;
    db.execute(
        "DELETE FROM wdeck_layout_xbox_patches_v1 WHERE owner=?1",
        [&owner],
    )?;
    assert_eq!(
        xbox::editor_base(&db, &owner)?.1.directions,
        Some(table("old.desktop"))
    );
    db.execute("DELETE FROM wdeck_layout_presets WHERE id=?1", [&base])?;
    let remaining: i64 = db.query_row(
        "SELECT COUNT(*) FROM wdeck_layout_directions_v1 WHERE kind='xbox' AND base=?1",
        [&base],
        |r| r.get(0),
    )?;
    assert_eq!(remaining, 0);
    xbox::select(&db, &owner, XBOX_ID)?;
    xbox::save_game_override(
        &db,
        &owner,
        patch(table("other.desktop")),
        owner_row(&db, &owner)?.revision,
    )?;
    db.execute(
        "DELETE FROM wdeck_layout_xbox_patches_v1 WHERE owner=?1",
        [&owner],
    )?;
    db.execute("DELETE FROM wdeck_layout_owners WHERE owner=?1", [&owner])?;
    let remaining: i64 = db.query_row(
        "SELECT COUNT(*) FROM wdeck_layout_directions_v1 WHERE subject=?1",
        [&owner],
        |r| r.get(0),
    )?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[test]
fn a_missing_legacy_carrier_loads_only_a_live_owners_table() -> Result<()> {
    let db = db();
    let owner = Uuid::new_v4().to_string();
    xbox::select(&db, &owner, XBOX_ID)?;
    xbox::save_game_override(&db, &owner, patch(vec![]), owner_row(&db, &owner)?.revision)?;
    let deletes: i64 = db.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE type='trigger' AND name='wdeck_directions_delete_xbox_patches_v1'", [], |r| r.get(0))?;
    assert_eq!(deletes, 0);
    db.execute(
        "DELETE FROM wdeck_layout_xbox_patches_v1 WHERE owner=?1",
        [&owner],
    )?;
    assert!(xbox::has_game_override(&db, &owner)?);
    assert_eq!(xbox::editor_base(&db, &owner)?.1.directions, Some(vec![]));
    db.execute("DELETE FROM wdeck_layout_owners WHERE owner=?1", [&owner])?;
    assert!(!xbox::has_game_override(&db, &owner)?);
    // An orphan companion row cannot grant a new owner an override.
    db.execute(
        "INSERT INTO wdeck_layout_directions_v1 VALUES('xbox',?1,?2,1,1,'[]')",
        params![owner, XBOX_ID],
    )?;
    assert!(!xbox::has_game_override(&db, &owner)?);
    assert_eq!(xbox::editor_base(&db, &owner)?.1.directions, None);
    Ok(())
}

#[test]
fn malformed_or_unknown_version_data_never_becomes_a_default_table() -> Result<()> {
    for (version, entries) in [
        (2, "[]".to_string()),
        (1, "{}".into()),
        (1, " ".repeat(32769)),
        (
            1,
            "[{\"sequence\":[\"up\"],\"binding\":{\"kind\":\"disabled\"}}]".into(),
        ),
    ] {
        let db = db();
        let id = copy(&db, DESKTOP_ID, "Bad", false)?;
        db.execute(
            "INSERT INTO wdeck_layout_directions_v1 VALUES('preset',?1,?2,1,?3,?4)",
            params![id, DESKTOP_ID, version, entries],
        )?;
        assert!(resolve(&db, &id).is_err());
    }
    Ok(())
}

#[test]
#[ignore = "requires the pre-editor executable built from tests/fixtures/legacy_directions.rs"]
fn real_old_editor_round_trip_keeps_direction_tables_separate_from_actions() -> Result<()> {
    let exe = std::env::var_os("WDECK_LEGACY_DIRECTION_TEST").unwrap();
    let owner = Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("directions-{owner}.db"));
    let legacy = |step: &str| {
        let result = std::process::Command::new(&exe)
            .args(["--exact", step, "--nocapture"])
            .env("WDECK_LAYOUT_TEST_DB", &path)
            .env("WDECK_LAYOUT_TEST_OWNER", &owner)
            .status()
            .unwrap();
        assert!(result.success());
    };
    legacy("seed");
    let db = Connection::open(&path)?;
    install_schema(&db)?;
    let mut saved = Vec::new();
    for name in ["Legacy", "Pad", "Managed"] {
        let id: String = db.query_row(
            "SELECT id FROM wdeck_layout_presets WHERE name=?1",
            [name],
            |r| r.get(0),
        )?;
        let mut edited = patch(table(&format!("{name}.desktop")));
        edited.bindings.insert(
            Button::West,
            Binding::SwitchApplication {
                id: "removed.desktop".into(),
            },
        );
        put_preset_patch(&db, &id, edited, 1, true)?;
        saved.push((id, name));
    }
    put_owner_patch(
        &db,
        &owner,
        OutputMode::KeyboardMouse,
        patch(vec![]),
        owner_row(&db, &owner)?.revision,
        false,
    )?;
    drop(db);
    legacy("revisit");
    let db = Connection::open(&path)?;
    install_schema(&db)?;
    assert!(configured(&db, Some(&owner), false)?
        .1
        .preset
        .directions
        .is_empty());
    for (id, name) in saved {
        let layout = resolve(&db, &id)?.0;
        assert_eq!(layout.directions, table(&format!("{name}.desktop")));
        assert_eq!(layout.binding(Button::West), Binding::Disabled);
        assert_eq!(row(&db, &id)?.name, format!("Edited {name}"));
        let current = row(&db, &id)?;
        put_preset_patch(&db, &id, current.patch, current.revision, true)?;
        assert_eq!(resolve(&db, &id)?.0.directions, layout.directions);
    }
    for name in ["Legacy", "Pad", "Managed"] {
        let copied: String = db.query_row(
            "SELECT id FROM wdeck_layout_presets WHERE name=?1",
            [format!("Old copied {name}")],
            |r| r.get(0),
        )?;
        assert_eq!(
            resolve(&db, &copied)?.0.directions,
            table(&format!("{name}.desktop"))
        );
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
    Ok(())
}

#[test]
#[ignore = "requires the pre-editor executable built from tests/fixtures/legacy_directions.rs"]
fn real_old_xbox_save_keeps_direction_only_and_closed_tables_without_a_carrier() -> Result<()> {
    let exe = std::env::var_os("WDECK_LEGACY_DIRECTION_TEST").unwrap();
    let owner = Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("directions-xbox-{owner}.db"));
    let seed = std::process::Command::new(&exe)
        .args(["--exact", "seed"])
        .env("WDECK_LAYOUT_TEST_DB", &path)
        .env("WDECK_LAYOUT_TEST_OWNER", &owner)
        .status()
        .unwrap();
    assert!(seed.success());
    let db = Connection::open(&path)?;
    install_schema(&db)?;
    let named: String = db.query_row(
        "SELECT id FROM wdeck_layout_presets WHERE name='Managed'",
        [],
        |r| r.get(0),
    )?;
    let mut lost = Vec::new();
    for base in [XBOX_ID, named.as_str()] {
        for closed in [false, true] {
            for clear in [false, true] {
                let owner = Uuid::new_v4().to_string();
                xbox::select(&db, &owner, base)?;
                let expected = if closed {
                    vec![]
                } else {
                    table("keep.desktop")
                };
                let mut edited = patch(expected.clone());
                if clear {
                    edited.bindings.insert(Button::West, Binding::Disabled);
                }
                xbox::save_game_override(&db, &owner, edited, owner_row(&db, &owner)?.revision)?;
                let mut legacy = std::process::Command::new(&exe);
                legacy
                    .args(["--exact", "xbox_save", "--nocapture"])
                    .env("WDECK_LAYOUT_TEST_DB", &path)
                    .env("WDECK_LAYOUT_TEST_EDIT_OWNER", &owner);
                if clear {
                    legacy.env("WDECK_LAYOUT_TEST_CLEAR", "1");
                }
                assert!(legacy.status().unwrap().success());
                install_schema(&db)?;
                let (_, saved, _) = xbox::editor_base(&db, &owner)?;
                if saved.directions != Some(expected.clone()) {
                    lost.push(format!("base={base} closed={closed} clear={clear}"));
                    continue;
                }
                if base == XBOX_ID {
                    assert_eq!(xbox::assigned(&db, &owner)?, XBOX_ID);
                    assert_eq!(
                        xbox::configured(&db, &owner)?.preset.directions,
                        default_directions()
                    );
                    assert!(xbox::has_game_override(&db, &owner)?);
                    xbox::select(&db, &owner, xbox::GAME_XBOX_ID)?;
                } else {
                    assert_eq!(xbox::assigned(&db, &owner)?, base);
                }
                assert_eq!(xbox::configured(&db, &owner)?.preset.directions, expected);
                xbox::save_game_override(
                    &db,
                    &owner,
                    LayoutPatch::default(),
                    owner_row(&db, &owner)?.revision,
                )?;
                let (_, saved, _) = xbox::editor_base(&db, &owner)?;
                assert_eq!(saved.directions, None);
            }
        }
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
    assert!(lost.is_empty(), "lost direction tables: {lost:?}");
    Ok(())
}

#[test]
#[ignore = "requires the pre-editor executable built from tests/fixtures/legacy_directions.rs"]
fn real_old_keyboard_save_keeps_direction_only_and_closed_tables() -> Result<()> {
    let exe = std::env::var_os("WDECK_LEGACY_DIRECTION_TEST").unwrap();
    let seed_owner = Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("directions-keyboard-{seed_owner}.db"));
    assert!(std::process::Command::new(&exe)
        .args(["--exact", "seed"])
        .env("WDECK_LAYOUT_TEST_DB", &path)
        .env("WDECK_LAYOUT_TEST_OWNER", &seed_owner)
        .status()
        .unwrap()
        .success());
    let db = Connection::open(&path)?;
    install_schema(&db)?;
    for closed in [false, true] {
        for clear in [false, true] {
            let owner = Uuid::new_v4().to_string();
            let expected = if closed {
                vec![]
            } else {
                table("keep.desktop")
            };
            let mut edited = patch(expected.clone());
            if clear {
                edited.bindings.insert(Button::West, Binding::Disabled);
            }
            put_owner_patch(&db, &owner, OutputMode::KeyboardMouse, edited, 0, false)?;
            let mut legacy = std::process::Command::new(&exe);
            legacy
                .args(["--exact", "keyboard_save", "--nocapture"])
                .env("WDECK_LAYOUT_TEST_DB", &path)
                .env("WDECK_LAYOUT_TEST_EDIT_OWNER", &owner);
            if clear {
                legacy.env("WDECK_LAYOUT_TEST_CLEAR", "1");
            }
            assert!(legacy.status().unwrap().success());
            install_schema(&db)?;
            assert_eq!(
                owner_row(&db, &owner)?.patches.keyboard.directions,
                Some(expected.clone())
            );
            assert_eq!(
                configured(&db, Some(&owner), false)?.1.preset.directions,
                expected
            );
        }
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
    Ok(())
}
