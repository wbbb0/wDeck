use super::*;
use wdeck_workflow::WorkerEvent;

fn start_path(
    wizard: &mut Workflow,
    fixture: &Fixture,
    pick: PickedPath,
    copy: bool,
) -> Result<String> {
    let draft = wizard.add_from(&fixture.db, pick)?;
    let [Outcome::Show(key)] = draft.as_slice() else {
        panic!("expected a draft");
    };
    if copy {
        field(wizard, fixture, key, "mode", "1")?;
    }
    let out = field(wizard, fixture, key, "start", "")?;
    assert!(matches!(out.as_slice(), [Outcome::Show(started)] if started == key));
    Ok(key.clone())
}

fn hold_storage_lane(wizard: &mut Workflow, fixture: &Fixture) -> Result<WorkerEvent> {
    // A single file needs no advisory traversal. Keep the Create completion
    // out of the actor so the next job stays Creating for the whole exercise.
    let first = fixture._temp.path().join("first.exe");
    fs::write(&first, b"first")?;
    start_path(wizard, fixture, file(first), true)?;
    Ok(wizard.events().recv_timeout(Duration::from_secs(5))?)
}

fn wait_for_entry(
    wizard: &mut Workflow,
    fixture: &Fixture,
    key: &str,
    path: &str,
) -> Result<String> {
    loop {
        let page = wizard.page(key).unwrap();
        if let Some(row) = page
            .fields
            .iter()
            .find(|row| row.key.starts_with("entry-file-") && row.detail == path)
        {
            return Ok(row.key.clone());
        }
        event(wizard, fixture, register)?;
    }
}

fn check_queued_folder_entries(copy: bool) -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let first = hold_storage_lane(&mut wizard, &fixture)?;
    let source = &fixture.source;
    fs::create_dir(source.join("a"))?;
    fs::create_dir(source.join("b"))?;
    fs::write(source.join("a/Run.EXE"), b"first match")?;
    fs::write(source.join("b/Run.EXE"), b"selected match")?;
    let key = start_path(&mut wizard, &fixture, folder(source.clone()), copy)?;
    let entry_a = wait_for_entry(&mut wizard, &fixture, &key, "a/Run.EXE")?;
    let entry_b = wait_for_entry(&mut wizard, &fixture, &key, "b/Run.EXE")?;
    assert_ne!(entry_a, entry_b);
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.field(&entry_a).unwrap().detail, "a/Run.EXE");
    assert_eq!(page.progress, "等待存储任务");
    let id = page.import.as_ref().unwrap().task.parse()?;
    assert!(wdeck_storage::load(&fixture.db, id)?.is_none());

    field(&mut wizard, &fixture, &key, &entry_b, "")?;
    field(&mut wizard, &fixture, &key, "step-3", "")?;
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.field("entry-path-info-0").unwrap().detail, "b/Run.EXE");
    assert!(!page.accepts(page.revision, "art-next", ""));
    assert!(!page.accepts(page.revision, "confirm", ""));
    assert_eq!(fixture.count()?, 0);

    wizard.handle(&fixture.db, first, register)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.field("entry-path-info-0").unwrap().detail, "b/Run.EXE");
    assert!(page.accepts(page.revision, "confirm", ""));
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn a_queued_copy_offers_full_paths_before_its_storage_job_exists() -> Result<()> {
    check_queued_folder_entries(true)
}

#[test]
fn a_queued_reference_offers_full_paths_before_its_storage_job_exists() -> Result<()> {
    check_queued_folder_entries(false)
}

#[test]
fn sealing_drops_early_selection_when_its_path_disappears() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let first = hold_storage_lane(&mut wizard, &fixture)?;
    let source = &fixture.source;
    fs::write(source.join("gone.jar"), b"selected match")?;
    let key = start_path(&mut wizard, &fixture, folder(source.clone()), true)?;
    let entry = wait_for_entry(&mut wizard, &fixture, &key, "gone.jar")?;
    field(&mut wizard, &fixture, &key, &entry, "")?;
    fs::remove_file(source.join("gone.jar"))?;

    wizard.handle(&fixture.db, first, register)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.field("entry-file-0").unwrap().detail, "起動.exe");
    assert!(page.field("entry-file-1").is_none());
    assert!(page.field("confirm").is_none());
    assert_eq!(page.error, "之前的启动文件已失效，请重新选择");
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn candidate_events_cannot_reopen_a_cancelled_queued_import() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let first = hold_storage_lane(&mut wizard, &fixture)?;
    let key = start_path(&mut wizard, &fixture, folder(fixture.source.clone()), true)?;
    let discovered = wizard.events().recv_timeout(Duration::from_secs(5))?;
    wizard.cancel(&fixture.db, &key)?;
    wizard.handle(&fixture.db, discovered, register)?;
    wizard.handle(&fixture.db, first, register)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.page(&key).is_none());
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn an_empty_early_scan_leaves_manual_selection_to_the_sealed_manifest() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let first = hold_storage_lane(&mut wizard, &fixture)?;
    fs::remove_file(fixture.source.join("起動.exe"))?;
    fs::write(fixture.source.join("data.bin"), b"manual entry")?;
    let key = start_path(&mut wizard, &fixture, folder(fixture.source.clone()), false)?;
    loop {
        let page = wizard.page(&key).unwrap();
        if page.note == "未找到常见启动文件，等待文件清单" {
            assert!(page.field("entry-file-0").is_none());
            assert!(page.field("runner").is_none());
            break;
        }
        event(&mut wizard, &fixture, register)?;
    }
    wizard.handle(&fixture.db, first, register)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.field("entry-file-0").unwrap().detail, "data.bin");
    assert!(page.field("runner").is_some());
    assert_eq!(fixture.count()?, 0);
    Ok(())
}
