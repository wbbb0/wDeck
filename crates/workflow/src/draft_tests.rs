use super::*;

fn directory(path: impl Into<PathBuf>) -> PickedPath {
    PickedPath {
        path: path.into(),
        directory: true,
        entry_hint: None,
    }
}

#[test]
fn drafts_keep_their_identity_through_picking_and_submission() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = Connection::open_in_memory()?;
    let mut workflow = Workflow::open(&db, temp.path().join("library"), temp.path().join("art"))?;
    let first_path = temp.path().join("a/Game");
    let second_path = temp.path().join("b/Game");
    let home = shown_task(workflow.add(&db)?);
    let local = shown_task(workflow.add_from(&db, directory(first_path.clone()))?);
    let duplicate = shown_task(workflow.add_from(&db, directory(first_path.clone()))?);
    assert_ne!(local, duplicate);
    assert_eq!(workflow.draft_id(&home).map(task_key), Some(home.clone()));
    assert_eq!(workflow.draft_id(&local).map(task_key), Some(local.clone()));
    let picker = workflow.picker(&home, Pick::Source)?;
    let [Outcome::OpenPicker(Pick::Source, path)] = picker.as_slice() else {
        panic!("expected the draft's source picker");
    };
    assert!(path.as_os_str().is_empty());
    workflow.select(&db, &home, Pick::Source, directory(second_path.clone()))?;
    assert_eq!(
        workflow.local_draft_source(&home),
        Some(second_path.as_path())
    );
    assert_eq!(
        workflow.local_draft_source(&local),
        Some(first_path.as_path())
    );
    let cards = workflow.cards();
    assert!(cards
        .iter()
        .any(|card| card.id == home && card.subtitle.ends_with("/b")));
    assert!(cards
        .iter()
        .any(|card| card.id == local && card.subtitle.ends_with("/a")));

    assert_eq!(shown_task(workflow.start(&db, &local)?), local);
    assert!(workflow.has_card(&local) && !workflow.is_draft(&local));
    assert!(workflow.start(&db, &duplicate).is_err());
    assert!(workflow.is_draft(&duplicate));
    assert_eq!(shown_task(workflow.start(&db, &home)?), home);
    let another = shown_task(workflow.add_from(&db, directory(temp.path().join("c/Game")))?);
    assert!(workflow.is_draft(&another));
    workflow.cancel(&db, &duplicate)?;
    assert!(!workflow.has_card(&duplicate));
    assert!(workflow.has_card(&local) && workflow.has_card(&home));
    Ok(())
}

#[test]
fn backing_out_discards_only_an_untouched_empty_draft() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let mut workflow = Workflow::open(&db, "/library".into(), "/art".into())?;
    let untouched = shown_task(workflow.add(&db)?);
    let configured = shown_task(workflow.add(&db)?);
    workflow.change_value(&db, &configured, "mode", "1")?;
    let selected = shown_task(workflow.add_from(&db, directory("/incoming/Game"))?);
    for key in [&untouched, &configured, &selected] {
        assert!(matches!(workflow.back(&db, key)?.as_slice(), [Outcome::Dismiss(id)] if id == key));
    }
    assert!(!workflow.has_card(&untouched));
    assert!(workflow.has_card(&configured));
    assert!(workflow.has_card(&selected));
    Ok(())
}

#[test]
fn legacy_draft_is_moved_once_without_rewriting_its_data() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let mut workflow = Workflow::open(&db, "/library".into(), "/art".into())?;
    let other = shown_task(workflow.add_from(&db, directory("/incoming/Other"))?);
    let mut legacy = Task::new("/alternative".into());
    choose_source(&mut legacy, directory("/incoming/Legacy"));
    legacy.mode = ImportMode::Move;
    legacy.mode_explicit = true;
    save(&db, "import:draft", &legacy)?;
    let data_at = |key: &str| {
        db.query_row(
            "SELECT data FROM workflow_tasks WHERE task_key = ?1",
            [key],
            |row| row.get::<_, String>(0),
        )
    };
    let data = data_at("import:draft")?;
    let migrated = task_key(legacy.id);
    for _ in 0..2 {
        let workflow = Workflow::open(&db, "/library".into(), "/art".into())?;
        assert_eq!(workflow.draft_id(&migrated), Some(legacy.id));
        assert!(workflow.is_draft(&other));
        assert_eq!(workflow.tasks[&migrated].root, legacy.root);
        assert_eq!(workflow.tasks[&migrated].mode, ImportMode::Reference);
        assert!(workflow.tasks[&migrated].message.contains("重启"));
        assert!(data_at("import:draft").is_err());
        assert_eq!(data_at(&migrated)?, data);
    }
    Ok(())
}
