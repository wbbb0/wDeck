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
    let empty = workflow.page(&untouched).unwrap();
    for mode in ["0", "1", "2", "3"] {
        assert!(!empty.accepts(empty.revision, "mode", mode));
        workflow.change_value(&db, &untouched, "mode", mode)?;
    }
    assert_eq!(workflow.tasks[&untouched].mode, None);
    assert_eq!(workflow.tasks[&untouched].revision, empty.revision);
    workflow.task(&configured)?.name = "已编辑".into();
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
fn draft_back_and_confirmations_respect_the_task_and_pending_picker() -> Result<()> {
    use wdeck_protocol::ImportClose;
    let db = Connection::open_in_memory()?;
    let mut w = Workflow::open(&db, "/library".into(), "/art".into())?;
    let a = shown_task(w.add(&db)?);
    let b = shown_task(w.add(&db)?);
    let original = w.close_policy(&a).unwrap();
    assert_eq!(original.action, ImportClose::DiscardDraft);
    assert!(w.confirm_close(&db, &b, original)?.is_empty());
    w.picker(&a, Pick::Source)?;
    w.picker(&b, Pick::Source)?;
    w.back(&db, &a)?;
    assert!(w.picking(&a) && w.picking(&b));
    w.select(&db, &a, Pick::Source, directory("/picked"))?;
    assert!(w.confirm_close(&db, &a, original)?.is_empty());
    assert_eq!(w.local_draft_source(&a), Some(Path::new("/picked")));
    let current = w.close_policy(&a).unwrap();
    w.confirm_close(&db, &a, current)?;
    assert!(!w.has_card(&a) && w.picking(&b));
    assert!(w.confirm_close(&db, &a, current)?.is_empty());
    w.dismiss_all_pickers();
    assert!(w.has_card(&b) && !w.picking(&b));
    w.task(&b)?.name = "old draft".into();
    w.back(&db, &b)?;
    assert!(w.has_card(&b));
    Ok(())
}

#[test]
fn action_versions_follow_lifecycle_instead_of_progress() -> Result<()> {
    use wdeck_protocol::ImportClose;
    let db = Connection::open_in_memory()?;
    let mut w = Workflow::open(&db, "/library".into(), "/art".into())?;
    let key = shown_task(w.add(&db)?);
    let draft = w.close_policy(&key).unwrap();
    w.task(&key)?.step = Step::Preparing;
    let copying = w.close_policy(&key).unwrap();
    assert_eq!(copying.action, ImportClose::CancelJob);
    w.task(&key)?.bump();
    assert_eq!(w.close_policy(&key), Some(copying));
    assert!(w.confirm_close(&db, &key, draft)?.is_empty());
    for step in [Step::Publishing, Step::Cancelling, Step::Done, Step::Review] {
        w.task(&key)?.step = step;
        let policy = w.close_policy(&key).unwrap();
        assert_eq!(policy.action, ImportClose::CloseView);
        assert_eq!(policy.can_hide, step != Step::Review);
        assert!(w.confirm_close(&db, &key, copying)?.is_empty());
        assert!(w.confirm_close(&db, &key, policy)?.is_empty());
        assert!(w.has_card(&key));
        assert!(!w.parked.contains(&key));
    }
    w.task(&key)?.step = Step::Done;
    w.task(&key)?.issue = Some(Issue::Io);
    assert!(!w.close_policy(&key).unwrap().can_hide);
    Ok(())
}

#[test]
fn legacy_draft_is_moved_once_without_rewriting_its_data() -> Result<()> {
    let db = Connection::open_in_memory()?;
    let mut workflow = Workflow::open(&db, "/library".into(), "/art".into())?;
    let other = shown_task(workflow.add_from(&db, directory("/incoming/Other"))?);
    let mut legacy = Task::new("/alternative".into());
    choose_source(&mut legacy, directory("/incoming/Legacy"));
    legacy.mode = Some(ImportMode::Move);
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
        assert_eq!(workflow.tasks[&migrated].mode, Some(ImportMode::Copy));
        assert!(workflow.tasks[&migrated].message.contains("重启"));
        assert!(data_at("import:draft").is_err());
        assert_eq!(data_at(&migrated)?, data);
    }
    Ok(())
}

#[test]
fn source_kind_and_current_move_scope_guard_the_plan_and_actions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = Connection::open_in_memory()?;
    let library = tmp.path().join("Games");
    let downloads = tmp.path().join("Downloads");
    std::fs::create_dir(&downloads)?;
    std::fs::create_dir(&library)?;
    let mut w = Workflow::open(&db, library.clone(), tmp.path().join("art"))?;
    let source = downloads.join("Game");
    let key = shown_task(w.add_from(&db, directory(&source))?);
    let original = w.tasks[&key].revision;
    for value in ["0", "2", "3", "01", "invalid"] {
        w.change_value(&db, &key, "mode", value)?;
        assert_eq!(w.tasks[&key].revision, original);
    }
    w.set_move_roots(vec![downloads, library.clone()])?;
    std::fs::create_dir(&source)?;
    std::fs::create_dir(source.join("steamapps"))?;
    let preview = storage::preview_import(
        &source,
        &library,
        &w.move_roots,
        false,
        &Cancellation::default(),
    );
    assert_eq!(
        preview.blocked(ImportMode::Move),
        Some(storage::PlanBlock::MoveVolume)
    );
    w.task(&key)?.preview_plan = Some(preview);
    let page = w.page(&key).unwrap();
    assert!(!page.accepts(page.revision, "mode", "3"));
    assert!(page.accepts(page.revision, "mode", "1"));
    w.change_value(&db, &key, "mode", "3")?;
    assert_eq!(w.tasks[&key].mode, Some(ImportMode::Copy));
    w.task(&key)?.preview_plan = None;
    w.change_value(&db, &key, "mode", "3")?;
    assert_eq!(initial_plan(&w.tasks[&key])?.mode, ImportMode::Copy);
    std::fs::remove_dir(source.join("steamapps"))?;
    let valid = storage::preview_import(
        &source,
        &library,
        &w.move_roots,
        false,
        &Cancellation::default(),
    );
    w.task(&key)?.preview_plan = Some(valid);
    w.change_value(&db, &key, "mode", "3")?;
    assert_eq!(initial_plan(&w.tasks[&key])?.mode, ImportMode::Move);
    w.picker(&key, Pick::Source)?;
    w.select(&db, &key, Pick::Source, directory(&source))?;
    assert_eq!(initial_plan(&w.tasks[&key])?.mode, ImportMode::Copy);
    assert!(w.tasks[&key].preview_plan.is_none());
    w.change_value(&db, &key, "mode", "3")?;
    assert_eq!(initial_plan(&w.tasks[&key])?.mode, ImportMode::Copy);
    w.task(&key)?.preview_plan = Some(valid);
    w.change_value(&db, &key, "mode", "3")?;
    w.set_move_roots(Vec::new())?;
    assert_eq!(initial_plan(&w.tasks[&key])?.mode, ImportMode::Copy);
    w.task(&key)?.mode = Some(ImportMode::Move);
    assert!(w.start(&db, &key).is_err());
    w.task(&key)?.mode = Some(ImportMode::ExtractRar);
    assert!(w.start(&db, &key).is_err());
    w.task(&key)?.mode = Some(ImportMode::Copy);
    w.task(&key)?.root = PathBuf::new();
    assert!(w.start(&db, &key).is_err());
    assert!(w.is_draft(&key) && !w.busy() && storage::list(&db)?.is_empty());
    Ok(())
}

#[test]
fn interrupted_move_before_a_manifest_reopens_the_plan_on_retry() -> Result<()> {
    for state in [None, Some(JobState::Pending), Some(JobState::Waiting)] {
        let temp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let library = temp.path().join("Games");
        let art = temp.path().join("art");
        let downloads = temp.path().join("Downloads");
        let source = downloads.join("Game");
        std::fs::create_dir_all(&source)?;
        std::fs::create_dir(&library)?;
        let roots = vec![downloads, library.clone()];
        let mut w = Workflow::open(&db, library.clone(), art.clone())?;
        w.set_move_roots(roots.clone())?;
        let mut task = Task::new(library.clone());
        choose_source(&mut task, directory(&source));
        task.mode = Some(ImportMode::Move);
        task.step = Step::Creating;
        if let Some(state) = state {
            task.step = Step::Preparing;
            let creation = storage::prepare_job_creation_with_source_kind(
                initial_plan(&task)?,
                Some(&w.move_roots),
                Some(storage::SourceKind::Directory),
            )?;
            let job = storage::create_prepared_idempotent(&db, task.id, creation)?;
            if state == JobState::Waiting {
                storage::record_failure(&db, task.id, job.generation, Issue::SourceChanged)?;
            }
        }
        let key = task_key(task.id);
        save(&db, &key, &task)?;
        drop(w);
        let mut w = Workflow::open(&db, library, art)?;
        w.set_move_roots(roots)?;
        assert!(!w.busy());
        let retry = if state.is_some() {
            "retry"
        } else {
            "retry-create"
        };
        let revision = w.page(&key).unwrap().revision;
        let out = w.field(
            &db,
            &key,
            revision,
            retry,
            String::new(),
            |_, _, _| unreachable!(),
        )?;
        let [Outcome::Dismiss(old), Outcome::Show(new)] = out.as_slice() else {
            panic!("expected to recheck the move, got {out:?}");
        };
        assert_eq!(old, &key);
        assert_ne!(old, new);
        assert!(w.is_draft(new));
        assert_eq!(w.tasks[new].mode, Some(ImportMode::Copy));
        let page = w.page(new).unwrap();
        assert!(!page.accepts(page.revision, "mode", "3"));
        assert!(page.accepts(page.revision, "plan-check", ""));
        if state.is_some() {
            assert_eq!(
                storage::load(&db, task.id)?.unwrap().state,
                JobState::CancelPending
            );
            while w.busy() {
                let event = w.events().recv_timeout(std::time::Duration::from_secs(5))?;
                w.handle(&db, event, |_, _, _| unreachable!())?;
            }
        }
        assert!(!w.has_card(old) && w.has_card(new));
        assert!(source.is_dir());
    }
    Ok(())
}
