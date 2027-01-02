use super::*;
use crate::BuiltinLayout;
use wdeck_input::{Key, SystemAction};
use wdeck_protocol::SYSTEM_MONITOR_ID;

fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA trusted_schema=OFF;").unwrap();
    install_schema(&db).unwrap();
    db
}

fn app(id: &str) -> Binding {
    Binding::SwitchApplication { id: id.to_owned() }
}

fn keyboard() -> Binding {
    Binding::System {
        action: SystemAction::ToggleKeyboard,
    }
}

fn patch<const N: usize>(bindings: [(Button, Option<Binding>); N]) -> LayoutPatch {
    LayoutPatch {
        fn_bindings: bindings.into(),
        ..Default::default()
    }
}

#[test]
fn globals_have_one_factory_and_a_revision_checked_atomic_delta() -> Result<()> {
    let db = db();

    let copies = [DESKTOP_ID, GAMEPAD_ID, XBOX_ID]
        .map(|id| copy(&db, id, &format!("copy {id}"), true).unwrap());
    let layouts = || -> Result<Vec<Preset>> {
        let mut layouts = vec![
            system_shortcuts(&db)?,
            BuiltinLayout::Desktop.preset(&db)?,
            BuiltinLayout::Xbox.preset(&db)?,
        ];
        for id in [GAMEPAD_ID, &copies[0], &copies[1], &copies[2]] {
            layouts.push(resolve(&db, id)?.0.value);
        }
        Ok(layouts)
    };
    for layout in layouts()? {
        assert_eq!(layout.fn_bindings[&Button::Down], app(SYSTEM_MONITOR_ID));
        assert_eq!(layout.fn_bindings[&Button::Up], keyboard());
    }
    let moved = patch([
        (Button::Down, Some(app("firefox.desktop"))),
        (Button::Up, None),
        (Button::Right, Some(keyboard())),
        (Button::North, Some(Binding::Disabled)),
        (Button::West, None),
    ]);
    put_shortcuts(&db, &moved, 0)?;
    assert_eq!(
        put_shortcuts(&db, &LayoutPatch::default(), 0),
        Err(LayoutError::Changed)
    );
    install_schema(&db)?;
    assert_eq!(shortcut_revision(&db)?, 1);
    let mut expected = moved;
    expected.fn_bindings.remove(&Button::West);
    assert_eq!(shortcuts(&db)?, (expected, 1));
    for layout in layouts()? {
        assert_eq!(layout.fn_bindings[&Button::Down], app("firefox.desktop"));
        assert!(!layout.fn_bindings.contains_key(&Button::Up));
        assert_eq!(layout.fn_bindings[&Button::Right], keyboard());
        assert_eq!(layout.fn_bindings[&Button::North], Binding::Disabled);
    }
    put_shortcuts(
        &db,
        &patch([(Button::Down, Some(app(SYSTEM_MONITOR_ID)))]),
        1,
    )?;
    assert_eq!(shortcuts(&db)?, (LayoutPatch::default(), 2));
    assert_eq!(system_shortcuts(&db)?, factory().value);
    Ok(())
}

#[test]
fn invalid_global_configuration_never_reactivates_factory_keys() -> Result<()> {
    let db = db();
    for key in [
        Button::Home,
        Button::QuickAccess,
        Button::BackLeft,
        Button::LeftTrigger,
        Button::RightTrigger,
    ] {
        assert_eq!(
            put_shortcuts(&db, &patch([(key, Some(keyboard()))]), 0),
            Err(LayoutError::InvalidBinding)
        );
    }
    for action in [
        app(""),
        app("invalid/id"),
        Binding::Key { key: Key::F2 },
        Binding::System {
            action: SystemAction::SwitchApplication {
                version: 42,
                index: 1,
            },
        },
    ] {
        assert_eq!(
            put_shortcuts(&db, &patch([(Button::Down, Some(action))]), 0),
            Err(LayoutError::InvalidBinding)
        );
    }
    db.execute("UPDATE wdeck_layout_shortcuts_v1 SET bindings='bad'", [])?;
    assert!(system_shortcuts(&db).is_err());
    assert!(BuiltinLayout::Xbox.preset(&db).is_err());
    assert!(preset(&db, None).is_err());
    db.execute("DELETE FROM wdeck_layout_shortcuts_v1", [])?;
    install_schema(&db)?;
    assert!(system_shortcuts(&db).is_err());
    Ok(())
}

#[test]
fn explicit_same_values_resets_and_fn_conflicts_follow_only_their_own_layers() -> Result<()> {
    let db = db();
    let named = patch([
        (Button::Down, Some(app(SYSTEM_MONITOR_ID))),
        (Button::Up, None),
    ]);
    let id = create(&db, DESKTOP_ID, "Custom", false, Some(&named))?;
    let copy = copy(&db, &id, "Inherited", false)?;
    let owner = Uuid::new_v4().to_string();
    associate(&db, Some(&owner), Some(&copy), false)?;
    put_shortcuts(
        &db,
        &patch([
            (Button::Down, Some(app("other.desktop"))),
            (Button::Right, Some(keyboard())),
        ]),
        0,
    )?;
    let base = effective_base(&db, Some(&owner), false)?;
    assert_eq!(base.fn_bindings[&Button::Down], app(SYSTEM_MONITOR_ID));
    assert!(!base.fn_bindings.contains_key(&Button::Up));
    assert!(base.preset_fn_keys.contains(&Button::Up));
    let mut game = patch([(Button::Down, Some(Binding::Disabled))]);
    game.fn_button = Some(Some(Button::Right));
    put_owner_patch(&db, &owner, OutputMode::KeyboardMouse, game, 1, false)?;
    let game = configured(&db, Some(&owner), false)?.1.preset;
    assert!(game.owner_fn_keys.contains(&Button::Down));
    assert_eq!(game.fn_bindings[&Button::Down], Binding::Disabled);
    assert!(!game.fn_bindings.contains_key(&Button::Right));
    let mut run = patch([(Button::Down, Some(app("run.desktop")))]);
    run.fn_button = Some(Some(Button::BackRight));
    let active = game.apply(&run)?;
    assert_eq!(active.fn_bindings[&Button::Right], keyboard());
    assert_eq!(active.fn_bindings[&Button::Down], app("run.desktop"));
    assert_eq!(
        preset(&db, Some(&owner))?.fn_bindings[&Button::Down],
        Binding::Disabled
    );
    Ok(())
}

#[test]
fn switch_targets_round_trip_at_every_button_and_stick_position() -> Result<()> {
    let db = db();
    let mut selections = patch([(Button::Up, Some(app("first.desktop")))]);
    selections
        .bindings
        .insert(Button::South, app("second.desktop"));
    selections
        .left_directions
        .insert(Direction::Up, app("third.desktop"));
    selections
        .right_directions
        .insert(Direction::Right, app("fourth.desktop"));
    selections.fn_left_directions =
        Some(Some([(Direction::Down, Some(app("fifth.desktop")))].into()));
    selections.fn_right_directions =
        Some(Some([(Direction::Left, Some(app("sixth.desktop")))].into()));
    assert!(selections.new_applications_available(&selections, |_| false));
    assert!(!selections.new_applications_available(&LayoutPatch::default(), |_| false));
    for base in [DESKTOP_ID, XBOX_ID] {
        let id = create(&db, base, &format!("all {base}"), true, Some(&selections))?;
        assert_eq!(row(&db, &id)?.patch, selections);
        let raw = raw_row(&db, &id)?;
        assert!(!encode(&raw.patch)?.contains("desktop"));
        let mut compiled = resolve(&db, &id)?.0.value;
        let targets = compiled.compile_applications(1).unwrap();
        assert_eq!(targets.len(), 7);
        assert!(encode(&compiled).is_err());
        assert_eq!(
            put_preset_patch(&db, &id, LayoutPatch::default(), 99, true),
            Err(LayoutError::Changed)
        );
        assert_eq!(row(&db, &id)?.patch, selections);
        delete(&db, &id)?;
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM wdeck_layout_actions_v1", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
    }
    Ok(())
}

#[test]
fn old_same_key_edits_invalidate_only_that_field_even_if_placeholder_returns() -> Result<()> {
    let db = db();
    let id = create(
        &db,
        DESKTOP_ID,
        "Source",
        false,
        Some(&patch([
            (Button::Down, Some(app("lost.desktop"))),
            (Button::Up, Some(app("kept.desktop"))),
        ])),
    )?;
    let mut raw = raw_row(&db, &id)?.patch;
    for value in [None, Some(Binding::Disabled)] {
        raw.fn_bindings.insert(Button::Down, value);
        db.execute(
            "UPDATE wdeck_layout_presets SET patch=?1,revision=revision+1 WHERE id=?2",
            params![encode(&raw)?, id],
        )?;
    }
    let value = resolve(&db, &id)?.0;
    assert_eq!(value.fn_bindings[&Button::Down], Binding::Disabled);
    assert_eq!(value.fn_bindings[&Button::Up], app("kept.desktop"));
    Ok(())
}

#[test]
fn gamepad_absent_and_null_are_different_legacy_fields() -> Result<()> {
    let db = db();
    let id = copy(&db, GAMEPAD_ID, "Legacy pad", true)?;
    let initial = patch([(Button::Down, None)]);
    db.execute(
        "UPDATE wdeck_layout_presets SET patch=?2 WHERE id=?1",
        params![id, encode(&initial)?],
    )?;
    let newer = patch([
        (Button::Down, Some(keyboard())),
        (Button::Right, Some(Binding::Disabled)),
        (Button::North, Some(app("pad.desktop"))),
        (Button::East, None),
    ]);
    put_preset_patch(&db, &id, newer.clone(), 1, true)?;
    assert_eq!(raw_row(&db, &id)?.patch, initial);
    assert_eq!(row(&db, &id)?.patch, newer);
    let old = patch([(Button::Right, None)]);
    db.execute(
        "UPDATE wdeck_layout_presets SET patch=?2 WHERE id=?1",
        params![id, encode(&old)?],
    )?;
    let updated = row(&db, &id)?.patch;
    assert!(!updated.fn_bindings.contains_key(&Button::Down));
    assert_eq!(updated.fn_bindings[&Button::Right], None);
    assert_eq!(
        updated.fn_bindings[&Button::North],
        Some(app("pad.desktop"))
    );
    Ok(())
}

#[test]
#[ignore = "requires the pre-shortcut executable built from tests/fixtures/legacy_shortcuts.rs"]
fn legacy_editor_round_trip() -> Result<()> {
    let exe = std::env::var_os("WDECK_LEGACY_LAYOUT_TEST").unwrap();
    let owner = Uuid::new_v4().to_string();
    let xbox_owner = Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("layout-{owner}.db"));
    let legacy = |step: &str| {
        let result = std::process::Command::new(&exe)
            .args(["--exact", step, "--nocapture"])
            .env("WDECK_LAYOUT_TEST_DB", &path)
            .env("WDECK_LAYOUT_TEST_OWNER", &owner)
            .env("WDECK_LAYOUT_TEST_XBOX", &xbox_owner)
            .status()
            .unwrap();
        assert!(result.success());
    };
    legacy("seed");
    let db = Connection::open(&path)?;
    install_schema(&db)?;
    let id = assigned_id(&db, Some(&owner))?.unwrap();
    let pad: String = db.query_row(
        "SELECT id FROM wdeck_layout_presets WHERE name='Pad'",
        [],
        |row| row.get(0),
    )?;
    let old = Binding::Key { key: Key::Tab };
    assert_eq!(
        preset(&db, Some(&owner))?.binding_for_layer(Button::Down, true),
        old
    );
    let named = |name: &str| {
        db.query_row(
            "SELECT id FROM wdeck_layout_presets WHERE name=?1",
            [name],
            |r| r.get::<_, String>(0),
        )
    };
    let automatic = named("Automatic")?;
    let explicit = named("Explicit")?;
    for target in [&automatic, &explicit] {
        let mut migrated = row(&db, target)?;
        assert!(migrated.patch.overrides_fn(Button::Down));
        assert!(!migrated.patch.fn_bindings.contains_key(&Button::Down));
        if target == &explicit {
            migrated.patch.fn_bindings.insert(Button::Down, None);
        }
        put_preset_patch(&db, target, migrated.patch, migrated.revision, false)?;
    }
    let mut row = row(&db, &id)?;
    row.patch
        .bindings
        .insert(Button::West, app("replaced.desktop"));
    row.patch
        .fn_bindings
        .insert(Button::Right, Some(app("preserved.desktop")));
    put_preset_patch(&db, &id, row.patch, row.revision, false)?;
    let mut game = LayoutPatch::default();
    game.bindings.insert(Button::East, app("owner.desktop"));
    put_owner_patch(
        &db,
        &owner,
        OutputMode::KeyboardMouse,
        game,
        owner_row(&db, &owner)?.revision,
        false,
    )?;
    put_preset_patch(
        &db,
        &pad,
        patch([
            (Button::Up, Some(app("up.desktop"))),
            (Button::Down, Some(app("down.desktop"))),
        ]),
        1,
        true,
    )?;
    let mut xbox_base = LayoutPatch::default();
    xbox_base
        .bindings
        .insert(Button::North, app("xbox.desktop"));
    let xbox_id = create(&db, XBOX_ID, "Managed", true, Some(&xbox_base))?;
    xbox::select(&db, &xbox_owner, &xbox_id)?;
    let mut xbox_game = patch([(Button::Right, Some(app("xbox-fn.desktop")))]);
    xbox_game
        .bindings
        .insert(Button::South, app("xbox-replaced.desktop"));
    xbox::save_game_override(&db, &xbox_owner, xbox_game, 1)?;
    put_shortcuts(&db, &patch([(Button::Up, None)]), 0)?;
    drop(db);
    legacy("revisit");
    let db = Connection::open(&path)?;
    install_schema(&db)?;
    let automatic = resolve(&db, &automatic)?.0;
    let explicit = resolve(&db, &explicit)?.0;
    assert!(!automatic.bindings.contains_key(&Button::Down));
    assert!(!explicit.bindings.contains_key(&Button::Down));
    assert_eq!(automatic.fn_bindings[&Button::Down], app(SYSTEM_MONITOR_ID));
    assert!(!explicit.fn_bindings.contains_key(&Button::Down));
    let (layout, name) = resolve(&db, &id)?;
    assert_eq!(name, "Renamed");
    assert_eq!(
        layout.binding(Button::West),
        Binding::Key { key: Key::Space }
    );
    assert_eq!(layout.fn_bindings[&Button::Right], app("preserved.desktop"));
    assert_eq!(layout.binding_for_layer(Button::Down, true), old);
    assert!(!layout.fn_bindings.contains_key(&Button::Up));
    let game = preset(&db, Some(&owner))?;
    assert_eq!(
        game.binding(Button::North),
        Binding::Key { key: Key::Enter }
    );
    assert_eq!(game.binding(Button::East), app("owner.desktop"));
    let pad = resolve(&db, &pad)?.0;
    assert_eq!(pad.fn_bindings[&Button::Down], app("down.desktop"));
    assert_eq!(pad.fn_bindings[&Button::Up], app("up.desktop"));
    xbox::select(&db, &xbox_owner, XBOX_ID)?;
    xbox::select(&db, &xbox_owner, &xbox_id)?;
    let xbox = xbox::configured(&db, &xbox_owner)?.preset;
    assert_eq!(
        xbox.binding(Button::South),
        Binding::GamepadButton {
            button: Button::West
        }
    );
    assert_eq!(xbox.binding(Button::North), app("xbox.desktop"));
    assert_eq!(xbox.fn_bindings[&Button::Right], app("xbox-fn.desktop"));
    drop(db);
    std::fs::remove_file(&path).unwrap();
    Ok(())
}

#[test]
fn upgrade_protects_only_old_inherited_down_and_never_recreates_a_removed_reset() -> Result<()> {
    let db = db();
    let mut down = LayoutPatch::default();
    down.bindings.insert(Button::Down, Binding::Disabled);
    let named = create(&db, DESKTOP_ID, "Old desktop", true, Some(&down))?;
    let parent = create(
        &db,
        DESKTOP_ID,
        "Old parent",
        true,
        Some(&patch([(Button::Down, Some(keyboard()))])),
    )?;
    let child = create(&db, DESKTOP_ID, "Old child", true, Some(&down))?;
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id=?2",
        params![parent, child],
    )?;
    let pad = create(&db, GAMEPAD_ID, "Old gamepad", true, Some(&down))?;
    let owner = Uuid::new_v4().to_string();
    put_owner_patch(
        &db,
        &owner,
        OutputMode::KeyboardMouse,
        down.clone(),
        0,
        false,
    )?;
    let xbox_owner = Uuid::new_v4().to_string();
    xbox::select(&db, &xbox_owner, XBOX_ID)?;
    xbox::save_game_override(&db, &xbox_owner, down.clone(), 1)?;
    let tx = db.unchecked_transaction()?;
    companion::migrate(&tx)?;
    tx.commit()?;
    for id in [&named, &pad] {
        assert_eq!(raw_row(&db, id)?.patch, down);
        assert_eq!(
            resolve(&db, id)?.0.binding_for_layer(Button::Down, true),
            Binding::Disabled
        );
    }
    assert_eq!(
        resolve(&db, &child)?.0.fn_bindings[&Button::Down],
        keyboard()
    );
    assert_eq!(
        preset(&db, Some(&owner))?.binding_for_layer(Button::Down, true),
        Binding::Disabled
    );
    assert_eq!(
        xbox::configured(&db, &xbox_owner)?
            .preset
            .binding_for_layer(Button::Down, true),
        Binding::Disabled
    );
    let fresh = create(&db, DESKTOP_ID, "Fresh", true, Some(&down))?;
    put_preset_patch(&db, &named, down.clone(), 1, true)?;
    let mut cleared = row(&db, &pad)?.patch;
    cleared.bindings.remove(&Button::Down);
    put_preset_patch(&db, &pad, cleared, 1, true)?;
    put_owner_patch(
        &db,
        &owner,
        OutputMode::KeyboardMouse,
        patch([(Button::Down, Some(app("chosen.desktop")))]),
        1,
        false,
    )?;
    install_schema(&db)?;
    for id in [&named, &fresh, &pad] {
        assert_eq!(
            resolve(&db, id)?.0.fn_bindings[&Button::Down],
            app(SYSTEM_MONITOR_ID)
        );
    }
    assert_eq!(
        preset(&db, Some(&owner))?.fn_bindings[&Button::Down],
        app("chosen.desktop")
    );
    Ok(())
}

#[test]
fn companion_save_failure_rolls_back_raw_patch_revision_and_previous_actions() -> Result<()> {
    let db = db();
    let original = patch([(Button::Down, Some(app("first.desktop")))]);
    let id = create(&db, DESKTOP_ID, "Unchanged", false, Some(&original))?;
    db.execute_batch(
        "CREATE TRIGGER reject_action BEFORE INSERT ON wdeck_layout_actions_v1
        BEGIN SELECT RAISE(ABORT, 'reject'); END;",
    )?;
    let changed = patch([(Button::Up, Some(app("other.desktop")))]);
    assert_eq!(
        put_preset_patch(&db, &id, changed, 1, false),
        Err(LayoutError::Database)
    );
    let row = row(&db, &id)?;
    assert_eq!(row.revision, 1);
    assert_eq!(row.patch, original);
    Ok(())
}

fn migrated_down() -> Result<(Connection, String)> {
    let db = db();
    let mut down = LayoutPatch::default();
    down.bindings.insert(Button::Down, Binding::Disabled);
    let id = create(&db, DESKTOP_ID, "Old base", false, Some(&down))?;
    let tx = db.unchecked_transaction()?;
    companion::migrate(&tx)?;
    tx.commit()?;
    Ok((db, id))
}

#[test]
fn migrated_down_preview_drops_only_the_automatic_reset_with_its_base() -> Result<()> {
    let (db, id) = migrated_down()?;
    let mut edited = row(&db, &id)?.patch;
    edited.bindings.remove(&Button::Down);
    let preview = edited.apply(factory().value)?;
    put_preset_patch(&db, &id, edited, 1, false)?;
    assert_eq!(
        preview.fn_bindings.get(&Button::Down),
        Some(&app(SYSTEM_MONITOR_ID))
    );
    assert_eq!(resolve(&db, &id)?.0.value, preview);
    Ok(())
}

#[test]
fn migrated_down_explicit_null_is_retained_even_without_a_base_override() -> Result<()> {
    let (db, id) = migrated_down()?;
    let mut edited = row(&db, &id)?.patch;
    edited.bindings.remove(&Button::Down);
    edited.fn_bindings.insert(Button::Down, None);
    let preview = edited.apply(factory().value)?;
    put_preset_patch(&db, &id, edited, 1, false)?;
    assert_eq!(
        raw_row(&db, &id)?.patch.fn_bindings.get(&Button::Down),
        Some(&None)
    );
    assert_eq!(resolve(&db, &id)?.0.value, preview);
    Ok(())
}

#[test]
fn migrated_down_follow_and_base_reentry_cannot_restore_a_stale_marker() -> Result<()> {
    let (db, id) = migrated_down()?;
    let original = row(&db, &id)?.patch;
    assert_eq!(encode(&original)?, encode(&raw_row(&db, &id)?.patch)?);
    assert!(decode::<LayoutPatch>(r#"{"legacy_down":true}"#).is_err());
    assert!(resolve(&db, &id)?.0.preset_fn_keys.contains(&Button::Down));
    let mut reentered = original.clone();
    reentered.bindings.remove(&Button::Down);
    reentered.normalize_legacy_down();
    reentered.bindings.insert(Button::Down, Binding::Disabled);
    assert!(!reentered.overrides_fn(Button::Down));
    let mut follow = original;
    follow.follow_fn(Button::Down);
    assert_eq!(follow, reentered);
    put_preset_patch(&db, &id, follow, 1, false)?;
    install_schema(&db)?;
    let saved = resolve(&db, &id)?.0;
    assert!(!saved.preset_fn_keys.contains(&Button::Down));
    assert_eq!(saved.fn_bindings[&Button::Down], app(SYSTEM_MONITOR_ID));
    Ok(())
}
