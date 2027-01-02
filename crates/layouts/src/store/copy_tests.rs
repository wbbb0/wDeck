use super::*;
use wdeck_input::{Key, StickMode, SystemAction};
use wdeck_protocol::SYSTEM_MONITOR_ID;

fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA trusted_schema=OFF").unwrap();
    install_schema(&db).unwrap();
    db
}

fn next_owner() -> String {
    Uuid::new_v4().to_string()
}

fn application(id: &str) -> Binding {
    Binding::SwitchApplication { id: id.to_owned() }
}

fn example() -> LayoutPatch {
    LayoutPatch {
        directions: Some(vec![DirectionBinding {
            sequence: vec![Button::Up, Button::Left],
            binding: application("direction.desktop"),
        }]),
        bindings: [(Button::South, application("first.desktop"))].into(),
        fn_bindings: [
            (Button::Up, None),
            (Button::Down, Some(application(SYSTEM_MONITOR_ID))),
            (Button::North, Some(Binding::Disabled)),
        ]
        .into(),
        left_stick: Some(StickConfig::for_mode(StickMode::Mouse)),
        fn_right_stick: Some(Some(StickConfig::for_mode(StickMode::Scroll))),
        left_directions: [(Direction::Up, Binding::Key { key: Key::Tab })].into(),
        fn_left_directions: Some(Some(
            [
                (Direction::Up, Some(application("upper.desktop"))),
                (Direction::Right, Some(application("right.desktop"))),
            ]
            .into(),
        )),
        ..Default::default()
    }
}

// Simulate a copy made by the previous editor, which persisted mutable parents.
fn child(db: &Connection, parent: &str, name: &str) -> Result<String> {
    let id = copy(db, parent, name, true)?;
    put_preset_patch(db, &id, LayoutPatch::default(), 1, true)?;
    db.execute(
        "UPDATE wdeck_layout_presets SET base=?1 WHERE id=?2",
        params![parent, id],
    )?;
    Ok(id)
}

#[test]
fn builtins_are_the_only_templates_and_implicit_shortcuts_survive_restart() -> Result<()> {
    let db = db();
    let ids = list(&db, true)?
        .into_iter()
        .map(|item| item.id)
        .collect::<Vec<_>>();
    assert_eq!(ids, [DESKTOP_ID, XBOX_ID]);
    for base in ids {
        assert_eq!(rename(&db, &base, "Changed"), Err(LayoutError::ReadOnly));
        assert_eq!(delete(&db, &base), Err(LayoutError::ReadOnly));
        let (lower, patch) = copy_base(&db, &base)?;
        assert_eq!(patch, LayoutPatch::default());
        assert_eq!(
            lower.fn_bindings[&Button::Up],
            Binding::System {
                action: SystemAction::ToggleKeyboard
            }
        );
        assert_eq!(
            lower.fn_bindings[&Button::Down],
            application(SYSTEM_MONITOR_ID)
        );
        let id = create(&db, &base, &format!("copy {base}"), false, Some(&patch))?;
        install_schema(&db)?;
        assert!(row(&db, &id)?.patch.fn_bindings.is_empty());
        assert!(resolve(&db, &id)?.0 == lower);
    }
    Ok(())
}

#[test]
fn copy_draft_is_pure_and_saves_only_an_independent_snapshot() -> Result<()> {
    for base in [DESKTOP_ID, XBOX_ID] {
        let db = db();
        let source = create(&db, base, "Source", false, Some(&example()))?;
        Speed {
            left: 275,
            right: Some(773),
        }
        .save(&db, &source)?;
        let (lower, mut patch) = copy_base(&db, &source)?;
        assert_eq!(list(&db, false)?.len(), 3);
        assert_eq!(patch, example());
        assert_eq!(lower.mode, resolve(&db, base)?.0.mode);
        patch.bindings.insert(Button::West, Binding::Disabled);
        let expected = resolve(&db, &source)?.0;
        let direct = copy(&db, &source, "Direct", false)?;
        let edited = create(&db, &source, "Edited", false, Some(&patch))?;
        assert_eq!(row(&db, &edited)?.base, base);
        assert_eq!(row(&db, &edited)?.patch, patch);
        put_preset_patch(&db, &source, LayoutPatch::default(), 1, false)?;
        Speed::inherit(&db, &source)?;
        delete(&db, &source)?;
        install_schema(&db)?;
        assert!(resolve(&db, &direct)?.0 == expected);
        let saved = resolve(&db, &edited)?.0;
        assert_eq!(saved.value.left_stick.speed, 275.);
        assert_eq!(Speed::load(&db, &edited)?.unwrap().right, Some(773));
        assert_eq!(saved.value.bindings[&Button::West], Binding::Disabled);
        assert_eq!(saved.directions, expected.directions);
        assert_eq!(saved.value.fn_bindings, expected.value.fn_bindings);
        let follower = copy(&db, base, "Following", false)?;
        assert!(Speed::load(&db, &follower)?.is_none());
    }
    Ok(())
}

#[test]
fn old_chain_flattens_per_field_and_delete_detaches_only_direct_children() -> Result<()> {
    for base in [DESKTOP_ID, XBOX_ID] {
        let db = db();
        let parent = create(&db, base, "Root", false, Some(&example()))?;
        let middle = child(&db, &parent, "Middle")?;
        let nested = LayoutPatch {
            fn_left_directions: Some(Some([(Direction::Up, None)].into())),
            left_directions: [(Direction::Up, application("nested.desktop"))].into(),
            fn_right_stick: Some(None),
            fn_bindings: [(Button::North, None)].into(),
            ..Default::default()
        };
        put_preset_patch(&db, &middle, nested, 2, false)?;
        let leaf = child(&db, &middle, "Leaf")?;
        let snapshot = resolve(&db, &leaf)?.0;
        let fork = copy(&db, &leaf, "Fork", false)?;
        assert_eq!(row(&db, &fork)?.base, base);
        assert!(resolve(&db, &fork)?.0 == snapshot);
        delete(&db, &parent)?;
        assert_eq!(row(&db, &leaf)?.base, middle);
        assert_eq!(row(&db, &middle)?.base, base);
        assert!(resolve(&db, &leaf)?.0 == snapshot);
        assert_eq!(
            snapshot.value.fn_stick_directions[0].as_ref().unwrap()[0],
            application("nested.desktop")
        );
        assert_eq!(
            snapshot.value.fn_stick_directions[0].as_ref().unwrap()[1],
            application("right.desktop")
        );
        assert_eq!(snapshot.value.fn_right_stick, None);
        assert_eq!(snapshot.directions, example().directions.unwrap());
        let old: i64 = db.query_row(
            "SELECT (SELECT count(*) FROM wdeck_layout_actions_v1 WHERE base=?1)
            + (SELECT count(*) FROM wdeck_layout_directions_v1 WHERE base=?1)",
            [&parent],
            |row| row.get(0),
        )?;
        assert_eq!(old, 0);
    }
    Ok(())
}

#[test]
fn default_xbox_is_for_games_and_ordinary_windows_use_desktop() -> Result<()> {
    let db = db();
    let game = next_owner();
    let profile = create(&db, XBOX_ID, "Custom", false, Some(&example()))?;
    for id in [XBOX_ID, profile.as_str()] {
        associate(&db, None, Some(id), false)?;
        install_schema(&db)?;
        assert!(uses_xbox(&db, &game)?);
        assert_eq!(assigned_id(&db, Some(&game))?, None);
        assert_eq!(name(&db, Some(&game))?, resolve(&db, id)?.1);
        assert_eq!(preset(&db, Some(&game))?, resolve(&db, id)?.0.value);
        assert_eq!(
            preset_with_gamepad(&db, None, true)?,
            resolve(&db, DESKTOP_ID)?.0.value
        );
        assert_eq!(configured(&db, None, false)?.0, LayoutSource::Fallback);
        associate(&db, Some(&game), Some(DESKTOP_ID), false)?;
        assert!(!uses_xbox(&db, &game)?);
        assert_eq!(preset(&db, Some(&game))?.mode, OutputMode::KeyboardMouse);
        associate(&db, Some(&game), None, false)?;
        assert!(uses_xbox(&db, &game)?);
    }
    let fresh = next_owner();
    let (lower, _, revision) = xbox::editor_base(&db, &fresh)?;
    assert!(lower == resolve(&db, &profile)?.0);
    assert_eq!(revision, 0);
    xbox::save_game_override(
        &db,
        &fresh,
        LayoutPatch {
            directions: Some(vec![]),
            ..Default::default()
        },
        revision,
    )?;
    associate(&db, None, Some(DESKTOP_ID), false)?;
    assert_eq!(assigned_id(&db, Some(&fresh))?, Some(profile));
    assert!(xbox::configured(&db, &fresh)?.preset.directions.is_empty());
    assert!(!uses_xbox(&db, &game)?);
    Ok(())
}

#[test]
fn deletion_resets_real_assignments_and_does_not_revive_dormant_ones() -> Result<()> {
    let db = db();
    let a = next_owner();
    let b = next_owner();
    let c = next_owner();
    let mouse = copy(&db, DESKTOP_ID, "Mouse", false)?;
    let xbox = copy(&db, XBOX_ID, "Xbox profile", false)?;
    associate(&db, None, Some(&xbox), false)?;
    associate(&db, Some(&a), Some(&mouse), false)?;
    associate(&db, Some(&b), Some(&mouse), false)?;
    xbox::select(&db, &b, &xbox)?;
    xbox::save_game_override(&db, &b, example(), owner_row(&db, &b)?.revision)?;
    let impact = delete_impact(&db, &mouse)?;
    assert_eq!(impact.games, 1);
    assert!(!impact.is_default);
    delete_checked(&db, &mouse, impact)?;
    assert_eq!(assigned_id(&db, Some(&a))?, None);
    assert!(uses_xbox(&db, &a)?);
    assert_eq!(assigned_id(&db, Some(&b))?, Some(xbox.clone()));
    let impact = delete_impact(&db, &xbox)?;
    assert!(impact.is_default);
    assert_eq!(impact.games, 1);
    xbox::select(&db, &c, &xbox)?;
    assert_eq!(
        delete_checked(&db, &xbox, impact),
        Err(LayoutError::Changed)
    );
    assert_eq!(delete_impact(&db, &xbox)?.games, 2);
    delete(&db, &xbox)?;
    install_schema(&db)?;
    assert_eq!(default_id(&db)?, DESKTOP_ID);
    for owner in [a, b, c] {
        assert_eq!(choice(&db, &owner)?, Some(false));
        assert_eq!(assigned_id(&db, Some(&owner))?, None);
        assert!(!uses_xbox(&db, &owner)?);
    }
    let count: i64 = db.query_row(
        "SELECT (SELECT count(*) FROM wdeck_layout_xbox_patches_v1 WHERE base=?1)
         + (SELECT count(*) FROM wdeck_layout_directions_v1 WHERE base=?1)
         + (SELECT count(*) FROM wdeck_layout_actions_v1 WHERE base=?1)",
        [&xbox],
        |row| row.get(0),
    )?;
    assert_eq!(count, 0);
    Ok(())
}

#[test]
fn deletion_failure_keeps_old_chain_default_and_assignments_intact() -> Result<()> {
    let db = db();
    let owner = next_owner();
    let source = create(&db, DESKTOP_ID, "Root", false, Some(&example()))?;
    let linked = child(&db, &source, "Old copy")?;
    associate(&db, Some(&owner), Some(&source), false)?;
    associate(&db, None, Some(&source), false)?;
    db.execute_batch(
        "CREATE TRIGGER reject_delete BEFORE DELETE ON wdeck_layout_presets
        BEGIN SELECT RAISE(ABORT,'reject'); END;",
    )?;
    assert_eq!(delete(&db, &source), Err(LayoutError::Database));
    assert_eq!(row(&db, &linked)?.base, source);
    assert_eq!(row(&db, &linked)?.revision, 2);
    assert_eq!(default_id(&db)?, source);
    assert_eq!(assigned_id(&db, Some(&owner))?, Some(source));
    Ok(())
}

#[test]
fn editing_a_legacy_parent_freezes_children_and_keeps_their_mouse_policy() -> Result<()> {
    let db = db();
    let parent = create(&db, DESKTOP_ID, "Root", false, Some(&example()))?;
    let sibling = child(&db, &parent, "Untouched")?;
    Speed {
        left: 311,
        right: None,
    }
    .save(&db, &sibling)?;
    let before = resolve(&db, &sibling)?.0;
    put_preset_patch(&db, &parent, LayoutPatch::default(), 1, false)?;
    let saved = row(&db, &sibling)?;
    assert_eq!(saved.base, DESKTOP_ID);
    assert_eq!(saved.revision, 3);
    assert!(resolve(&db, &sibling)?.0 == before);
    assert_eq!(Speed::load(&db, &sibling)?.unwrap().left, 311);
    assert_eq!(
        put_preset_patch(&db, &sibling, LayoutPatch::default(), 2, false),
        Err(LayoutError::Changed)
    );
    Ok(())
}

#[test]
fn deleting_the_old_default_clears_pre_choice_selections_and_keeps_legacy_gamepad_data(
) -> Result<()> {
    let db = db();
    let game = next_owner();
    let id = copy(&db, DESKTOP_ID, "Previous", false)?;
    associate(&db, None, Some(&id), false)?;
    db.execute(
        "INSERT INTO wdeck_layout_owners(owner,preset) VALUES(?1,?2)",
        params![game, id],
    )?;
    delete(&db, &id)?;
    assert_eq!(default_id(&db)?, DESKTOP_ID);
    assert_eq!(choice(&db, &game)?, Some(false));
    assert_eq!(assigned_id(&db, Some(&game))?, None);
    associate(&db, Some(&game), Some(GAMEPAD_ID), true)?;
    associate(&db, None, Some(XBOX_ID), false)?;
    assert!(!uses_xbox(&db, &game)?);
    assert_eq!(
        preset_with_gamepad(&db, Some(&game), true)?.mode,
        OutputMode::Gamepad
    );
    assert_eq!(preset(&db, Some(&game))?.mode, OutputMode::KeyboardMouse);
    assert_eq!(assigned_id(&db, Some(&game))?.as_deref(), Some(GAMEPAD_ID));
    Ok(())
}

#[test]
fn a_stale_private_choice_does_not_clear_an_active_builtin_on_delete() -> Result<()> {
    let db = db();
    let owner = next_owner();
    let id = copy(&db, XBOX_ID, "Former", false)?;
    xbox::select(&db, &owner, &id)?;
    db.execute(
        "UPDATE wdeck_layout_owners SET revision=revision+1 WHERE owner=?1",
        [&owner],
    )?;
    assert_eq!(delete_impact(&db, &id)?.games, 0);
    delete(&db, &id)?;
    assert_eq!(choice(&db, &owner)?, Some(true));
    assert_eq!(assigned_id(&db, Some(&owner))?.as_deref(), Some(XBOX_ID));
    Ok(())
}

#[test]
fn a_broken_xbox_default_does_not_prevent_desktop_fallback_or_grant_game_output() -> Result<()> {
    let db = db();
    let game = next_owner();
    let id = copy(&db, XBOX_ID, "Invalid", false)?;
    associate(&db, None, Some(&id), false)?;
    db.execute(
        "UPDATE wdeck_layout_xbox_presets_v1 SET patch='bad' WHERE preset=?1",
        [&id],
    )?;
    assert_eq!(preset(&db, None)?.mode, OutputMode::KeyboardMouse);
    assert_eq!(preset(&db, Some(&game)), Err(LayoutError::Database));
    assert_eq!(default_id(&db)?, id);
    Ok(())
}

#[test]
fn deletion_rechecks_game_identity_and_dormant_overrides_at_the_same_count() -> Result<()> {
    let db = db();
    let a = next_owner();
    let b = next_owner();
    let id = copy(&db, XBOX_ID, "Custom", false)?;
    xbox::select(&db, &a, &id)?;
    let first = delete_impact(&db, &id)?;
    associate(&db, Some(&a), None, false)?;
    xbox::select(&db, &b, &id)?;
    assert_eq!(first.games, delete_impact(&db, &id)?.games);
    assert_eq!(delete_checked(&db, &id, first), Err(LayoutError::Changed));
    xbox::save_game_override(&db, &b, example(), owner_row(&db, &b)?.revision)?;
    associate(&db, Some(&b), None, false)?;
    let dormant = delete_impact(&db, &id)?;
    xbox::select(&db, &b, XBOX_ID)?;
    xbox::save_game_override(&db, &b, example(), owner_row(&db, &b)?.revision)?;
    assert_eq!(dormant, delete_impact(&db, &id)?);
    xbox::select(&db, &b, &id)?;
    let changed = LayoutPatch {
        directions: Some(vec![]),
        ..Default::default()
    };
    xbox::save_game_override(&db, &b, changed.clone(), owner_row(&db, &b)?.revision)?;
    associate(&db, Some(&b), None, false)?;
    assert_eq!(dormant.games, delete_impact(&db, &id)?.games);
    assert_eq!(delete_checked(&db, &id, dormant), Err(LayoutError::Changed));
    xbox::select(&db, &b, &id)?;
    assert_eq!(xbox::editor_base(&db, &b)?.1, changed);
    Ok(())
}

#[test]
fn full_library_keeps_old_shortcuts_without_materializing_extra_presets() -> Result<()> {
    let db = db();
    for index in 0..MAX_CUSTOM {
        copy(
            &db,
            if index % 2 == 0 { XBOX_ID } else { DESKTOP_ID },
            &format!("Profile {index}"),
            false,
        )?;
    }
    let old = LayoutPatch {
        fn_bindings: [(Button::Right, Some(application("legacy.desktop")))].into(),
        ..Default::default()
    };
    put_shortcuts(&db, &old, 0)?;
    install_schema(&db)?;
    assert_eq!(
        copy(&db, DESKTOP_ID, "Overflow", false),
        Err(LayoutError::TooMany)
    );
    let library = list(&db, false)?;
    assert_eq!(library.len(), MAX_CUSTOM as usize + 2);
    for layout in library {
        let (lower, overlay) = copy_base(&db, &layout.id)?;
        assert_eq!(
            lower.fn_bindings[&Button::Right],
            application("legacy.desktop")
        );
        assert_eq!(overlay, LayoutPatch::default());
    }
    Ok(())
}
