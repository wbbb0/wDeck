use anyhow::Result;
use rusqlite::{params, Connection, Transaction};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use uuid::Uuid;
use wdeck_protocol::{Artwork, GameAction, GameTask, GameTaskKind, Pick, PickedPath, Runner};
use wdeck_workflow::{Installation, Outcome, Workflow};

#[path = "cases/entry_discovery.rs"]
mod entry_discovery;
#[path = "../../../tests/fixtures/nup.rs"]
mod nup;
#[path = "cases/packages.rs"]
mod packages;

fn shown(out: Vec<Outcome>) -> String {
    out.into_iter()
        .find_map(|ev| match ev {
            Outcome::Show(key) => Some(key),
            _ => None,
        })
        .expect("expected import card")
}

fn file(path: PathBuf) -> PickedPath {
    PickedPath {
        entry_hint: None,
        path,
        directory: false,
    }
}
fn folder(path: PathBuf) -> PickedPath {
    PickedPath {
        entry_hint: None,
        path,
        directory: true,
    }
}

struct Fixture {
    _temp: TempDir,
    source: PathBuf,
    library: PathBuf,
    art: PathBuf,
    db: Connection,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("作品");
        let library = temp.path().join("library");
        let art = temp.path().join("art");
        fs::create_dir(&source)?;
        fs::create_dir(&library)?;
        fs::create_dir(&art)?;
        fs::write(source.join("起動.exe"), b"synthetic fixture")?;
        let db = Connection::open(temp.path().join("core.sqlite"))?;
        db.execute_batch("CREATE TABLE installations(id TEXT PRIMARY KEY, data TEXT)")?;
        Ok(Self {
            _temp: temp,
            source,
            library,
            art,
            db,
        })
    }

    fn open(&self) -> Result<Workflow> {
        Workflow::open(&self.db, self.library.clone(), self.art.clone())
    }

    fn count(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT COUNT(*) FROM installations", [], |row| row.get(0))?)
    }

    fn installation(&self) -> Result<Installation> {
        Ok(Installation {
            native_id: None,
            id: Uuid::new_v4(),
            name: "已登记的游戏".into(),
            developer: String::new(),
            origin: Some(wdeck_storage::RootIdentity::capture(&self.source)?),
            root: self.source.clone(),
            entry: "起動.exe".into(),
            runner: Runner::Proton,
            art: Artwork::default(),
            vndb_work: None,
            vndb_release: None,
            category: "OTHER".into(),
            details: Default::default(),
            managed: None,
            position_version: 0,
        })
    }
}

fn start_edit(wizard: &mut Workflow, fixture: &Fixture, existing: Installation) -> Result<String> {
    let id = existing.id;
    let out = wizard.edit(&fixture.db, existing)?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected editor task");
    };
    assert!(!wizard.is_draft(key));
    assert!(wizard.editing(&id));
    assert_eq!(wizard.page(key).unwrap().step, 1);
    Ok(key.clone())
}

fn register(
    db: &Transaction<'_>,
    installation: &Installation,
    previous: Option<&Installation>,
) -> Result<()> {
    if let Some(previous) = previous {
        let data: String = db.query_row(
            "SELECT data FROM installations WHERE id=?",
            [previous.id.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(serde_json::from_str::<Installation>(&data)?, *previous);
    }
    db.execute(
        "INSERT INTO installations VALUES (?1, ?2)
        ON CONFLICT(id) DO UPDATE SET data=excluded.data",
        params![
            installation.id.to_string(),
            serde_json::to_string(installation)?
        ],
    )?;
    Ok(())
}

fn field(
    wizard: &mut Workflow,
    fixture: &Fixture,
    key: &str,
    field: &str,
    value: &str,
) -> Result<Vec<Outcome>> {
    let revision = wizard.page(key).unwrap().revision;
    wizard.field(&fixture.db, key, revision, field, value.into(), register)
}

fn event<F>(wizard: &mut Workflow, fixture: &Fixture, register: F) -> Result<Vec<Outcome>>
where
    F: FnOnce(&Transaction<'_>, &Installation, Option<&Installation>) -> Result<()>,
{
    let event = wizard.events().recv_timeout(Duration::from_secs(5))?;
    wizard.handle(&fixture.db, event, register)
}

fn start_copy(wizard: &mut Workflow, fixture: &Fixture) -> Result<String> {
    let draft_key = shown(wizard.add_from(&fixture.db, folder(fixture.source.clone()))?);
    field(wizard, fixture, &draft_key, "mode", "1")?;
    let outcomes = field(wizard, fixture, &draft_key, "start", "")?;
    let [Outcome::Show(key)] = outcomes.as_slice() else {
        panic!("expected task switch");
    };
    Ok(key.clone())
}

#[test]
fn only_the_last_closed_draft_can_release_the_shared_importer() -> Result<()> {
    let f = Fixture::new()?;
    let mut wizard = f.open()?;
    assert!(wizard.can_release_ui());
    let first = shown(wizard.add(&f.db)?);
    let second = shown(wizard.add(&f.db)?);
    assert!(!wizard.busy());
    assert!(!wizard.can_release_ui());
    wizard.cancel(&f.db, &first)?;
    assert!(!wizard.can_release_ui());
    wizard.cancel(&f.db, &second)?;
    assert!(wizard.can_release_ui());
    let copying = start_copy(&mut wizard, &f)?;
    assert!(!wizard.can_release_ui());
    wizard.back(&f.db, &copying)?;
    assert!(!wizard.can_release_ui());
    assert!(wizard.has_card(&copying));
    reach_confirm(&mut wizard, &f, &copying)?;
    assert!(!wizard.can_release_ui());
    Ok(())
}

fn reach_confirm(wizard: &mut Workflow, fixture: &Fixture, key: &str) -> Result<()> {
    for _ in 0..10 {
        let page = wizard.page(key).unwrap();
        if page.accepts(page.revision, "confirm", "") && !wizard.busy() {
            return Ok(());
        }
        if page.accepts(page.revision, "art-next", "") {
            break;
        }
        event(wizard, fixture, register)?;
    }
    field(wizard, fixture, key, "art-next", "")?;
    assert_eq!(wizard.page(key).unwrap().primary, "confirm");
    Ok(())
}

fn draft_mode(wizard: &Workflow, draft_key: &str) -> usize {
    let page = wizard.page(draft_key).unwrap();
    let field = page.field("mode").unwrap();
    let wdeck_protocol::Control::Choice { index, .. } = &field.control else {
        panic!("expected file handling choice");
    };
    (1..=3)
        .find(|id| field.choice_index(&id.to_string()) == Some(*index))
        .expect("expected stable handling value")
}

#[test]
fn source_kind_selects_the_mode_on_reselection_and_restart() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut w = fixture.open()?;
    let nas = fixture._temp.path().join("NasRoot/Game");
    let gvfs = PathBuf::from("/run/user/1000/gvfs/smb-share:server=fixture/FakeGame");
    let key = shown(w.add_from(&fixture.db, folder(nas.clone()))?);
    assert_eq!(draft_mode(&w, &key), 1);
    for (source, expected) in [
        (folder(gvfs), 1),
        (file(nas.join("archive.part2.RAR")), 2),
        (file(nas.join("old.r00")), 2),
        (folder(nas.join("game.rar")), 1),
        (file(nas.join("other.rar")), 2),
        (folder(nas), 1),
    ] {
        let old = w.page(&key).unwrap().revision;
        field(&mut w, &fixture, &key, "pick-source", "")?;
        w.select(&fixture.db, &key, Pick::Source, source)?;
        let current = w.page(&key).unwrap();
        assert!(!current.accepts(current.revision, "mode", "0"));
        assert!(!current.accepts(current.revision, "mode", "3"));
        for value in ["0", "3", if expected == 1 { "2" } else { "1" }] {
            field(&mut w, &fixture, &key, "mode", value)?;
        }
        w.field(&fixture.db, &key, old, "start", String::new(), register)?;
        assert_eq!(current.revision, w.page(&key).unwrap().revision);
        assert_eq!(draft_mode(&w, &key), expected);
        drop(w);
        w = fixture.open()?;
        assert_eq!(draft_mode(&w, &key), expected);
        assert!(w.is_draft(&key) && !w.busy());
    }
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn directory_hint_prevents_archive_detection_and_files_cannot_move() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let dir = fixture.source.with_file_name("Game.rar");
    fs::create_dir(&dir)?;
    let draft_key = shown(wizard.add_from(&fixture.db, folder(dir))?);
    assert_eq!(draft_mode(&wizard, &draft_key), 1);
    check_move_plan(&mut wizard, &fixture, &draft_key)?;
    field(&mut wizard, &fixture, &draft_key, "pick-source", "")?;
    wizard.select(
        &fixture.db,
        &draft_key,
        Pick::Source,
        file(fixture.source.join("起動.exe")),
    )?;
    let draft = wizard.page(&draft_key).unwrap();
    for value in ["0", "1", "2", "3"] {
        assert!(!draft.accepts(draft.revision, "mode", value));
    }
    assert!(draft.field("mode").unwrap().disabled);
    Ok(())
}

#[test]
fn a_selected_exe_cannot_turn_into_a_directory_during_preparation_or_retry() -> Result<()> {
    use wdeck_storage::{Issue, JobState, SourceKind};

    let fixture = Fixture::new()?;
    let path = fixture.source.join("起動.exe");
    let mut wizard = fixture.open()?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(path.clone()))?);
    field(&mut wizard, &fixture, &draft_key, "mode", "1")?;
    let out = field(&mut wizard, &fixture, &draft_key, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected import task");
    };
    let created = wizard.events().recv_timeout(Duration::from_secs(5))?;
    let original = path.with_extension("backup");
    fs::rename(&path, &original)?;
    fs::create_dir(&path)?;
    fs::write(path.join("extra.exe"), b"outside the chosen file scope")?;
    wizard.handle(&fixture.db, created, register)?;

    for attempt in 0..2 {
        if attempt != 0 {
            drop(wizard);
            // Older storage rows had no source kind, while the workflow
            // already preserved the caller's file-versus-directory choice.
            fixture.db.execute(
                "UPDATE storage_jobs SET plan = json_remove(plan, '$.source_kind')",
                [],
            )?;
            wizard = fixture.open()?;
            assert_eq!(
                wdeck_storage::list(&fixture.db)?.pop().unwrap().source_kind,
                Some(SourceKind::File)
            );
            field(&mut wizard, &fixture, key, "retry", "")?;
        }
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let job = wdeck_storage::list(&fixture.db)?.pop().unwrap();
        assert_eq!(job.source_kind, Some(SourceKind::File));
        assert_eq!(job.generation, attempt + 1);
        assert_eq!(job.state, JobState::Waiting);
        assert_eq!(job.issue, Some(Issue::SourceChanged));
        assert!(job.prepared.is_none());
        let page = wizard.page(key).unwrap();
        assert!(page.accepts(page.revision, "retry", ""));
        assert!(page.field("confirm").is_none());
        assert_eq!(fs::read_dir(&fixture.library)?.count(), 0);
        assert_eq!(fixture.count()?, 0);
    }
    assert_eq!(fs::read(original)?, b"synthetic fixture");
    assert!(path.join("extra.exe").exists());
    Ok(())
}

#[test]
fn an_old_draft_cannot_probe_or_start_until_the_source_scope_is_selected_again() -> Result<()> {
    let fixture = Fixture::new()?;
    let source = fixture.source.join("起動.exe");
    let mut wizard = fixture.open()?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(source.clone()))?);
    field(&mut wizard, &fixture, &draft_key, "mode", "1")?;
    drop(wizard);
    fixture.db.execute(
        "UPDATE workflow_tasks SET data = json_remove(data, '$.source_directory')",
        [],
    )?;
    fs::remove_file(&source)?;
    fs::create_dir(&source)?;
    fs::write(
        source.join("another.exe"),
        b"outside the old file selection",
    )?;
    let mut wizard = fixture.open()?;
    let page = wizard.page(&draft_key).unwrap();
    for action in ["plan-check", "start"] {
        assert!(!page.accepts(page.revision, action, ""));
        assert!(page
            .field(action)
            .unwrap()
            .unavailable
            .contains("重新选择来源"));
        assert!(field(&mut wizard, &fixture, &draft_key, action, "")?.is_empty());
    }
    assert!(wizard.events().is_empty() && !wizard.busy());
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    assert_eq!(fs::read_dir(&fixture.library)?.count(), 0);
    let draft_key = shown(wizard.add_from(&fixture.db, folder(source))?);
    let selected = wizard.page(&draft_key).unwrap();
    assert!(selected.accepts(selected.revision, "plan-check", ""));
    assert!(selected.accepts(selected.revision, "start", ""));
    Ok(())
}

#[test]
fn rejected_prepare_result_stays_actionable_until_sqlite_recovers() -> Result<()> {
    use wdeck_storage::JobState;

    for missing_source in [false, true] {
        let fixture = Fixture::new()?;
        let mut wizard = fixture.open()?;
        let key = start_copy(&mut wizard, &fixture)?;
        let created = wizard.events().recv_timeout(Duration::from_secs(5))?;
        let parked = fixture.source.with_extension("parked");
        if missing_source {
            fs::rename(&fixture.source, &parked)?;
        }
        wizard.handle(&fixture.db, created, register)?;
        fixture.db.execute_batch(
            "CREATE TRIGGER reject_prepare BEFORE UPDATE ON storage_jobs BEGIN
                 SELECT RAISE(ABORT, 'synthetic prepare recording failure');
             END;",
        )?;

        let mut outcomes = Vec::new();
        while wizard.busy() {
            outcomes.extend(event(&mut wizard, &fixture, register)?);
        }
        outcomes.retain(|out| !matches!(out, Outcome::Progress(_)));
        let [Outcome::ImportFailed(failure)] = outcomes.as_slice() else {
            panic!("expected one preparation failure notice");
        };
        assert_eq!(failure.id, key);
        assert!(failure.body.contains("准备结果暂未保存"));
        let pending = wdeck_storage::list(&fixture.db)?.pop().unwrap();
        assert_eq!(pending.state, JobState::Pending);
        assert!(pending.prepared.is_none());
        let blocked = wizard.page(&key).unwrap();
        assert!(!blocked.error.is_empty());
        assert!(blocked.accepts(blocked.revision, "retry", ""));
        assert!(blocked.accepts(blocked.revision, "reopen-plan", ""));
        wizard.show_pending_failure(&key);
        let modal = wizard.page(&key).unwrap();
        assert!(modal.dialog() && modal.accepts(modal.revision, "failure-dismiss", ""));
        assert!(!serde_json::to_string(&modal)?
            .contains(fixture._temp.path().to_string_lossy().as_ref()));
        assert!(modal.accepts(modal.revision, "retry", ""));
        assert_eq!(
            modal.field("retry").unwrap().footer.unwrap().nav,
            wdeck_protocol::Nav::Y
        );
        wizard.back(&fixture.db, &key)?;
        wizard.show_pending_failure(&key);
        assert!(!wizard.page(&key).unwrap().dialog());
        assert!(wizard
            .field(
                &fixture.db,
                &key,
                modal.revision,
                "failure-dismiss",
                String::new(),
                register
            )?
            .is_empty());
        field(&mut wizard, &fixture, &key, "failure-details", "")?;
        assert!(wizard.page(&key).unwrap().dialog());
        let retried = field(&mut wizard, &fixture, &key, "retry", "")?;
        let [Outcome::ImportFailed(next)] = retried.as_slice() else {
            panic!("retry should report that SQLite remains unavailable");
        };
        assert!(next.generation > failure.generation);
        wizard.show_pending_failure(&key);
        assert!(wizard.page(&key).unwrap().dialog());
        field(&mut wizard, &fixture, &key, "failure-dismiss", "")?;
        assert!(!wizard.busy());
        assert_eq!(
            wdeck_storage::load(&fixture.db, pending.id)?
                .unwrap()
                .generation,
            pending.generation
        );
        let blocked = wizard.page(&key).unwrap();
        assert!(blocked.accepts(blocked.revision, "retry", ""));

        fixture.db.execute_batch("DROP TRIGGER reject_prepare")?;
        if missing_source {
            fs::rename(parked, &fixture.source)?;
        }
        field(&mut wizard, &fixture, &key, "retry", "")?;
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let ready = wdeck_storage::load(&fixture.db, pending.id)?.unwrap();
        assert_eq!(ready.state, JobState::Ready);
        assert_eq!(ready.generation, pending.generation + 1);
        let ready = wizard.page(&key).unwrap();
        assert!(ready.field("confirm").is_some());
        assert!(ready.error.is_empty());
        assert_eq!(fixture.count()?, 0);
    }
    Ok(())
}

#[test]
fn rejected_cleanup_write_keeps_the_cancelled_task_actionable() -> Result<()> {
    use wdeck_storage::JobState;

    for (action, remaining) in [
        ("UPDATE ON storage_jobs", JobState::CancelPending),
        ("DELETE ON workflow_tasks", JobState::Cancelled),
    ] {
        let fixture = Fixture::new()?;
        let mut wizard = fixture.open()?;
        let key = start_copy(&mut wizard, &fixture)?;
        reach_confirm(&mut wizard, &fixture, &key)?;
        wizard.cancel(&fixture.db, &key)?;
        fixture.db.execute_batch(&format!(
            "CREATE TRIGGER reject_cleanup BEFORE {action} BEGIN
                 SELECT RAISE(ABORT, 'synthetic cleanup recording failure');
             END;"
        ))?;
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let stored = wdeck_storage::list(&fixture.db)?.pop().unwrap();
        assert_eq!(stored.state, remaining);
        let waiting = wizard.page(&key).unwrap();
        assert!(!waiting.error.is_empty());
        assert!(waiting.accepts(waiting.revision, "retry-cleanup", ""));

        fixture.db.execute_batch("DROP TRIGGER reject_cleanup")?;
        field(&mut wizard, &fixture, &key, "retry-cleanup", "")?;
        if remaining == JobState::Cancelled {
            assert!(!wizard.busy());
        }
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        assert!(wizard.page(&key).is_none());
        assert_eq!(
            wdeck_storage::load(&fixture.db, stored.id)?.unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(
            fs::read(fixture.source.join("起動.exe"))?,
            b"synthetic fixture"
        );
        assert_eq!(fixture.count()?, 0);
    }
    Ok(())
}

#[test]
fn rejected_cancel_and_confirm_writes_leave_the_prepared_task_intact() -> Result<()> {
    use wdeck_storage::JobState;

    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    let ready = wdeck_storage::list(&fixture.db)?.pop().unwrap();
    let original = wizard.page(&key).unwrap();
    fixture.db.execute_batch(
        "CREATE TRIGGER reject_transition BEFORE UPDATE ON workflow_tasks BEGIN
             SELECT RAISE(ABORT, 'synthetic task transition failure');
         END;",
    )?;
    assert!(wizard.cancel(&fixture.db, &key).is_err());
    let failures = field(&mut wizard, &fixture, &key, "confirm", "")?;
    assert!(matches!(failures.as_slice(), [Outcome::Inform(_)]));
    assert!(!wizard.busy());
    let still_confirming = wizard.page(&key).unwrap();
    assert_eq!(still_confirming.id, original.id);
    assert!(still_confirming.accepts(still_confirming.revision, "confirm", ""));
    assert_eq!(
        wdeck_storage::load(&fixture.db, ready.id)?,
        Some(ready.clone())
    );
    assert_eq!(fixture.count()?, 0);

    fixture.db.execute_batch("DROP TRIGGER reject_transition")?;
    wizard.cancel(&fixture.db, &key)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.page(&key).is_none());
    assert_eq!(
        wdeck_storage::load(&fixture.db, ready.id)?.unwrap().state,
        JobState::Cancelled
    );
    assert!(fixture.source.join("起動.exe").is_file());
    Ok(())
}

#[test]
fn unavailable_storage_state_during_publication_can_be_rechecked_without_a_publish() -> Result<()> {
    use wdeck_storage::JobState;

    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    let ready = wdeck_storage::list(&fixture.db)?.pop().unwrap();
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    fixture
        .db
        .execute_batch("ALTER TABLE storage_jobs RENAME TO unavailable_storage_jobs")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("publication was not authorized")
        })?;
    }
    let blocked = wizard.page(&key).unwrap();
    assert!(!blocked.error.is_empty());
    assert!(blocked.accepts(blocked.revision, "reconcile", ""));
    assert_eq!(fixture.count()?, 0);

    fixture
        .db
        .execute_batch("ALTER TABLE unavailable_storage_jobs RENAME TO storage_jobs")?;
    assert_eq!(
        wdeck_storage::load(&fixture.db, ready.id)?.unwrap().state,
        JobState::Ready
    );
    assert!(wdeck_storage::pending_operations(&fixture.db)?.is_empty());
    field(&mut wizard, &fixture, &key, "reconcile", "")?;
    assert!(!wizard.busy());
    assert_eq!(fixture.count()?, 0);
    let confirm = wizard.page(&key).unwrap();
    assert!(confirm.accepts(confirm.revision, "confirm", ""));
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

#[test]
fn plan_shows_real_space_and_refuses_a_sparse_file_larger_than_available_space() -> Result<()> {
    let fixture = Fixture::new()?;
    let huge = fixture.source.join("large.exe");
    let free = wdeck_storage::fs::Dir::open(&fixture.library)?.available()?;
    // Concurrent builds can release temporary files between our two statvfs calls.
    fs::File::create(&huge)?.set_len(free + (1 << 30))?;
    let mut wizard = fixture.open()?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(huge.clone()))?);
    field(&mut wizard, &fixture, &draft_key, "mode", "1")?;
    field(&mut wizard, &fixture, &draft_key, "plan-check", "")?;
    assert!(!wizard.page(&draft_key).unwrap().progress.is_empty());
    event(&mut wizard, &fixture, register)?;
    let page = wizard.page(&draft_key).unwrap();
    assert_ne!(page.field("plan-space").unwrap().value, "待确定");
    assert_ne!(page.field("plan-write").unwrap().value, "待确定");
    assert!(!page.accepts(page.revision, "start", ""));
    assert!(page
        .field("plan-mode-1")
        .unwrap()
        .detail
        .contains("可用空间"));
    for mode in ["0", "1", "2", "3"] {
        field(&mut wizard, &fixture, &draft_key, "mode", mode)?;
    }
    field(&mut wizard, &fixture, &draft_key, "start", "")?;
    assert_eq!(wizard.page(&draft_key).unwrap(), page);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    assert!(!fixture.library.join(".wdeck-staging").exists());
    Ok(())
}

#[test]
fn queued_cancel_creates_no_job_and_preparing_cancel_cleans_up_quietly() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let archive = fixture._temp.path().join("waiting.rar");
    fs::write(&archive, b"fixture for an injected password requirement")?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(archive))?);
    let waiting = field(&mut wizard, &fixture, &draft_key, "start", "")?;
    let [Outcome::Show(waiting)] = waiting.as_slice() else {
        panic!("missing archive task");
    };
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let stored = wdeck_storage::list(&fixture.db)?.pop().unwrap();
    wdeck_storage::record_failure(
        &fixture.db,
        stored.id,
        stored.generation,
        wdeck_storage::Issue::NeedPassword,
    )?;
    drop(wizard);

    let mut wizard = fixture.open()?;
    // A single file has no parallel directory discovery. Its first event
    // is therefore always the reserved Create completion.
    let initial = shown(wizard.add_from(&fixture.db, file(fixture.source.join("起動.exe")))?);
    field(&mut wizard, &fixture, &initial, "mode", "1")?;
    let first = shown(field(&mut wizard, &fixture, &initial, "start", "")?);
    let first_created = wizard.events().recv_timeout(Duration::from_secs(5))?;
    let next = fixture._temp.path().join("another game");
    fs::create_dir(&next)?;
    fs::write(next.join("entry.exe"), b"separate source")?;
    let draft_key = shown(wizard.add_from(&fixture.db, folder(next.clone()))?);
    field(&mut wizard, &fixture, &draft_key, "mode", "1")?;
    let out = field(&mut wizard, &fixture, &draft_key, "start", "")?;
    let [Outcome::Show(queued)] = out.as_slice() else {
        panic!("missing queued task");
    };
    assert!(wizard
        .cards()
        .iter()
        .any(|card| &card.id == queued && card.subtitle == "等待存储任务"));
    assert!(wizard
        .cards()
        .iter()
        .any(|card| &card.id == waiting && card.subtitle == "等待密码"));
    wizard.cancel(&fixture.db, queued)?;
    assert!(wizard.page(queued).is_none());
    wizard.handle(&fixture.db, first_created, register)?;
    wizard.cancel(&fixture.db, &first)?;
    assert!(wizard
        .cards()
        .iter()
        .any(|card| card.id == first && card.subtitle.contains("取消")));
    let mut outcomes = Vec::new();
    while wizard.busy() {
        outcomes.extend(event(&mut wizard, &fixture, register)?);
    }
    assert!(!outcomes.iter().any(|outcome| matches!(outcome, Outcome::Notify(toast) | Outcome::ImportFailed(toast) if toast.id == first)));
    assert!(wizard.page(&first).is_none());
    assert!(next.join("entry.exe").is_file());
    assert!(fixture.source.join("起動.exe").is_file());
    let jobs = wdeck_storage::list(&fixture.db)?;
    assert_eq!(jobs.len(), 2);
    assert!(jobs
        .iter()
        .any(|job| job.id == stored.id && job.issue == Some(wdeck_storage::Issue::NeedPassword)));
    Ok(())
}

#[test]
fn reopen_before_confirmation_does_not_create_a_metadata_snapshot() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("other.exe"), b"another executable")?;
    let mut wizard = fixture.open()?;
    let old = start_copy(&mut wizard, &fixture)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(!wizard.submitted(&old));
    let key = shown(field(&mut wizard, &fixture, &old, "reopen-plan", "")?);
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let data: String = fixture.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key=?",
        [&key],
        |r| r.get(0),
    )?;
    let draft: serde_json::Value = serde_json::from_str(&data)?;
    assert!(draft.get("submission").is_none() && draft.get("retained_metadata").is_none());
    let mut wizard = fixture.open()?;
    assert!(!wizard.submitted(&key));
    wizard.cancel(&fixture.db, &key)?;
    assert!(fixture.open()?.page(&key).is_none());
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn reopen_failed_file_handling_preserves_metadata_and_respects_an_existing_draft() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("other.exe"), b"another old executable")?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let page = wizard.page(&key).unwrap();
    assert!(!page.tabs);
    let selected = page.fields.iter().find(|f| f.detail == "起動.exe").unwrap();
    assert_eq!(selected.value, "Proton");
    assert!(!page.accepts(page.revision, "runner", "2"));
    field(&mut wizard, &fixture, &key, &selected.key, "")?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "back", "")?;
    field(&mut wizard, &fixture, &key, "tab-next", "")?;
    field(&mut wizard, &fixture, &key, "name", "保留标题")?;
    field(&mut wizard, &fixture, &key, "maker", "保留作者")?;
    field(&mut wizard, &fixture, &key, "art-next", "")?;
    fs::create_dir_all(fixture.library.join("OTHER/保留标题"))?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let other = fixture._temp.path().join("other");
    fs::create_dir(&other)?;
    let draft_key = shown(wizard.add_from(&fixture.db, folder(other.clone()))?);
    let draft_before = wizard.page(&draft_key).unwrap().revision;
    let reopened = shown(field(&mut wizard, &fixture, &key, "reopen-plan", "")?);
    assert_eq!(wizard.page(&draft_key).unwrap().revision, draft_before);
    wizard.cancel(&fixture.db, &draft_key)?;
    let draft_key = reopened;
    let draft: String = fixture.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key=?",
        [draft_key.as_str()],
        |row| row.get(0),
    )?;
    let draft: serde_json::Value = serde_json::from_str(&draft)?;
    assert_ne!(draft["name"], "保留标题");
    assert_eq!(draft["maker"], "");
    assert_eq!(draft["entry"], "起動.exe");
    assert_eq!(draft["runner"], "proton");
    assert_eq!(draft_mode(&wizard, &draft_key), 1);
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.page(&draft_key).is_some());
    assert_eq!(fixture.count()?, 0);

    fs::write(other.join("起動.exe"), b"new game with same entry name")?;
    fs::write(other.join("new.exe"), b"another new entry")?;
    field(&mut wizard, &fixture, &draft_key, "pick-source", "")?;
    wizard.select(&fixture.db, &draft_key, Pick::Source, folder(other))?;
    let out = field(&mut wizard, &fixture, &draft_key, "start", "")?;
    let [Outcome::Show(new_key)] = out.as_slice() else {
        panic!("missing replacement source task");
    };
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let page = wizard.page(new_key).unwrap();
    assert!(!page.tabs && page.field("entry-path").is_none() && page.field("runner").is_none());
    let selected = page.fields.iter().find(|f| f.detail == "new.exe").unwrap();
    field(&mut wizard, &fixture, new_key, &selected.key, "")?;
    field(&mut wizard, &fixture, new_key, "tab-next", "")?;
    let page = wizard.page(new_key).unwrap();
    assert_eq!(page.field("name").unwrap().value, "保留标题");
    assert_eq!(page.field("maker").unwrap().value, "保留作者");
    Ok(())
}

#[test]
fn a_local_source_defaults_to_a_managed_copy_and_keeps_the_original() -> Result<()> {
    let fixture = Fixture::new()?;
    let entry = fixture.source.join("起動.exe");
    let old = fs::metadata(&entry)?;
    let mut wizard = fixture.open()?;
    let published = publish_default(&mut wizard, &fixture, folder(fixture.source.clone()))?;
    let job = wdeck_storage::list(&fixture.db)?.pop().unwrap();
    assert_eq!(job.plan.mode, wdeck_storage::ImportMode::Copy);
    assert_eq!(job.plan.library_root, fixture.library);
    assert_eq!(published.root, fixture.library.join("OTHER/作品"));
    assert_eq!(published.entry, Path::new("起動.exe"));
    assert!(published.managed_location() && published.verify_origin());
    let actual = fs::metadata(&entry)?;
    assert_eq!((actual.dev(), actual.ino()), (old.dev(), old.ino()));
    assert_eq!(
        fs::read(published.root.join(&published.entry))?,
        fs::read(&entry)?
    );
    assert!(!fixture.source.join(".wdeck-staging").exists());
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

// Every worker reply, including one without outcomes, can refresh Home.
fn pending_tile(wizard: &Workflow, key: &str) -> GameTask {
    assert_eq!(wizard.card_keys().filter(|k| *k == key).count(), 1);
    let tile = wizard
        .import_tile(key)
        .expect("unpublished import must keep its tile");
    assert_eq!(
        wdeck_workflow::task_key(Uuid::parse_str(&tile.id).unwrap()),
        key
    );
    assert_eq!(tile.primary_action(), GameAction::ImportTask);
    assert!(!tile.available);
    assert!(wizard.page(key).is_some());
    assert_eq!(wizard.import_tile_task(key), tile.task);
    tile.task.unwrap()
}

#[test]
fn independent_drafts_multiple_jobs_and_copy_publish() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let draft_key = shown(wizard.add_from(&fixture.db, folder(fixture.source.clone()))?);
    let other = shown(wizard.add_from(&fixture.db, folder(fixture.library.clone()))?);
    assert_ne!(other, draft_key);
    assert_eq!(wizard.cards().len(), 2);
    assert!(wizard.import_tile(&draft_key).is_none());
    let page = wizard.page(&draft_key).unwrap();
    let source = page
        .fields
        .iter()
        .find(|field| field.key == "pick-source")
        .unwrap();
    assert_eq!(source.value, "作品");
    assert!(wizard
        .field(
            &fixture.db,
            &draft_key,
            page.revision + 1,
            "mode",
            "2".into(),
            register
        )?
        .is_empty());
    field(&mut wizard, &fixture, &draft_key, "mode", "1")?;
    let key = shown(field(&mut wizard, &fixture, &draft_key, "start", "")?);
    assert_eq!(key, draft_key);
    assert!(wizard.import_tile(&key).is_none());
    assert_eq!(fixture.count()?, 0);
    let blank = shown(wizard.add(&fixture.db)?);
    assert_eq!(wizard.cards().len(), 3);
    reach_confirm(&mut wizard, &fixture, &key)?;
    assert!(wizard.import_tile(&key).is_none());
    let revision = wizard.page(&key).unwrap().revision;
    let out = field(&mut wizard, &fixture, &key, "confirm", "")?;
    assert_eq!(
        out.iter()
            .filter(|item| matches!(item, Outcome::Submitted(id) if *id == key))
            .count(),
        1
    );
    assert!(wizard
        .field(
            &fixture.db,
            &key,
            revision,
            "confirm",
            String::new(),
            register
        )?
        .is_empty());
    let tile = wizard.import_tile(&key).expect("confirmed copy");
    let mut committing = false;
    let installation = loop {
        let state = pending_tile(&wizard, &key);
        assert_eq!(fixture.count()?, 0);
        if state.detail == "正在提交入库" {
            committing = true;
            assert_eq!(state.kind, GameTaskKind::Importing);
            assert_eq!(state.percent, None);
        }
        let outcomes = event(&mut wizard, &fixture, register)?;
        if let Some(Outcome::Published(result)) = outcomes
            .into_iter()
            .find(|outcome| matches!(outcome, Outcome::Published(_)))
        {
            break result;
        }
    };
    assert_eq!(installation.root, fixture.library.join("OTHER/作品"));
    assert_eq!(installation.entry, Path::new("起動.exe"));
    assert!(installation.managed_location());
    assert!(committing);
    assert_eq!(tile.id, installation.id.to_string());
    assert!(wizard.import_tile(&key).is_none());
    assert!(fixture.source.join("起動.exe").is_file());
    assert_eq!(fixture.count()?, 1);
    assert!(wizard.page(&blank).is_some());
    assert!(wizard.page(&other).is_some());
    Ok(())
}

#[test]
fn offline_existing_steam_metadata_update_keeps_entry_and_never_prepares_files() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = Installation {
        native_id: None,
        origin: None,
        id: Uuid::new_v4(),
        name: "Old title".into(),
        developer: "Maker".into(),
        root: PathBuf::from("/unavailable/steam-library"),
        entry: PathBuf::from("/unavailable/steam-library/game.exe"),
        runner: Runner::Steam,
        art: Artwork::default(),
        vndb_work: None,
        vndb_release: None,
        category: "OTHER".into(),
        details: Default::default(),
        managed: None,
        position_version: 0,
    };
    let tx = fixture.db.unchecked_transaction()?;
    register(&tx, &existing, None)?;
    tx.commit()?;
    let key = &start_edit(&mut wizard, &fixture, existing.clone())?;
    assert!(!wizard
        .page(key)
        .unwrap()
        .fields
        .iter()
        .any(|f| f.key == "inspect-pe"));
    field(&mut wizard, &fixture, key, "name", "New title")?;
    field(&mut wizard, &fixture, key, "category", "1")?;
    field(&mut wizard, &fixture, key, "released", "2023-02-29")?;
    assert!(!wizard.page(key).unwrap().error.is_empty());
    field(&mut wizard, &fixture, key, "released", "2024-02")?;
    field(&mut wizard, &fixture, key, "tab-next", "")?;
    let artwork = wizard.page(key).unwrap();
    assert!(artwork.field("local-cover").unwrap().checked(""));
    assert!(!artwork.fields.iter().any(|f| f.key == "inspect-pe"));
    field(&mut wizard, &fixture, key, "tab-next", "")?;
    let location = wizard.page(key).unwrap();
    assert_eq!(location.field("runtime").unwrap().value, "Steam");
    assert!(location.field("destination").is_none());
    field(&mut wizard, &fixture, key, "art-next", "")?;
    let outcomes = field(&mut wizard, &fixture, key, "confirm", "")?;
    let [Outcome::Published(result)] = outcomes.as_slice() else {
        panic!("expected metadata commit");
    };
    assert_eq!(result.name, "New title");
    assert_eq!(result.category, "RPG");
    assert_eq!(result.details.released, "2024-02");
    assert_eq!(result.root, existing.root);
    assert_eq!(result.developer, existing.developer);
    assert_eq!(result.entry, existing.entry);
    assert_eq!(result.runner, Runner::Steam);
    assert_eq!(result.id, existing.id);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn editing_another_game_cannot_open_the_current_unrelated_draft() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = fixture.installation()?;
    let draft_key = shown(wizard.add_from(&fixture.db, folder(fixture.source.clone()))?);
    let revision = wizard.page(&draft_key).unwrap().revision;
    let key = start_edit(&mut wizard, &fixture, existing.clone())?;
    assert_eq!(wizard.page(&draft_key).unwrap().revision, revision);
    assert!(
        matches!(wizard.edit(&fixture.db, existing.clone())?.as_slice(), [Outcome::Show(other)] if other == &key)
    );
    let another = Installation {
        id: Uuid::new_v4(),
        name: "另一个游戏".into(),
        ..existing.clone()
    };
    let separate = start_edit(&mut wizard, &fixture, another.clone())?;
    assert_ne!(key, separate);
    assert!(wizard.editing(&existing.id));
    assert!(wizard.editing(&another.id));
    let editing = wizard.page(&key).unwrap();
    assert!(editing.title.contains(&existing.name));
    assert_eq!(editing.field("name").unwrap().value, existing.name);
    assert_eq!(
        wizard.page(&separate).unwrap().field("name").unwrap().value,
        another.name
    );
    field(&mut wizard, &fixture, &key, "name", "仅一号草稿")?;
    assert_eq!(
        wizard.page(&separate).unwrap().field("name").unwrap().value,
        another.name
    );
    assert_eq!(wizard.page(&draft_key).unwrap().revision, revision);
    wizard.cancel(&fixture.db, &draft_key)?;
    assert!(wizard.page(&key).is_some() && wizard.page(&separate).is_some());
    wizard.cancel(&fixture.db, &key)?;
    assert!(!wizard.editing(&existing.id));
    assert!(wizard.editing(&another.id));
    Ok(())
}

#[test]
fn failed_or_cancelled_installed_pe_read_keeps_editor_safe_and_local_art_available() -> Result<()> {
    let fixture = Fixture::new()?;
    let existing = fixture.installation()?;
    let mut wizard = fixture.open()?;
    let key = start_edit(&mut wizard, &fixture, existing.clone())?;
    field(&mut wizard, &fixture, &key, "tab-next", "")?;
    let revision = wizard.page(&key).unwrap().revision;
    drop(wizard);

    let previous = fixture._temp.path().join("previous-root");
    fs::rename(&existing.root, &previous)?;
    fs::create_dir(&existing.root)?;
    fs::write(existing.root.join(&existing.entry), b"replacement entry")?;
    let mut reopened = fixture.open()?;
    assert!(reopened.page(&key).is_none());
    assert!(!reopened.busy());
    assert!(reopened.events().is_empty());
    assert!(reopened
        .field(
            &fixture.db,
            &key,
            revision,
            "inspect-pe",
            String::new(),
            register
        )?
        .is_empty());
    assert!(!reopened.busy());
    let fresh = start_edit(&mut reopened, &fixture, existing.clone())?;
    assert_ne!(fresh, key);
    let key = fresh;
    field(&mut reopened, &fixture, &key, "tab-next", "")?;
    field(&mut reopened, &fixture, &key, "inspect-pe", "")?;
    assert!(reopened.busy());
    event(&mut reopened, &fixture, register)?;
    let artwork = reopened.page(&key).unwrap();
    assert!(artwork.error.contains("无法读取"));
    assert!(artwork
        .fields
        .iter()
        .any(|field| field.key == "local-cover"));
    assert!(!artwork
        .fields
        .iter()
        .any(|field| field.key.starts_with("pe-icon-")));

    field(&mut reopened, &fixture, &key, "inspect-pe", "")?;
    reopened.cancel(&fixture.db, &key)?;
    let replacement_editor = start_edit(&mut reopened, &fixture, existing.clone())?;
    assert_ne!(replacement_editor, key);
    assert!(reopened.busy());
    event(&mut reopened, &fixture, register)?;
    assert!(!reopened.busy());
    assert!(reopened.page(&key).is_none());
    assert!(reopened.page(&replacement_editor).unwrap().error.is_empty());
    assert_eq!(fixture.count()?, 0);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn cancelling_before_worker_completion_does_not_publish() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    assert!(wizard.busy());
    assert!(wizard.import_tile(&key).is_none());
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.import_tile(&key).is_none());
    assert!(wizard.busy());
    for _ in 0..10 {
        if !wizard.busy() {
            break;
        }
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.page(&key).is_none());
    assert!(!wizard.busy());
    assert!(fixture.source.join("起動.exe").exists());
    assert_eq!(fixture.count()?, 0);
    assert_eq!(
        fs::read_dir(fixture.library.join(".wdeck-staging")).map_or(0, |dir| dir.count()),
        0
    );
    Ok(())
}

#[test]
fn open_edit_is_unique_and_idle_editor_does_not_prevent_quit() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = Installation {
        native_id: None,
        origin: None,
        id: Uuid::new_v4(),
        name: "existing".into(),
        developer: String::new(),
        root: fixture.source.clone(),
        entry: fixture.source.join("起動.exe"),
        runner: Runner::Proton,
        art: Artwork::default(),
        vndb_work: None,
        vndb_release: None,
        category: "OTHER".into(),
        details: Default::default(),
        managed: None,
        position_version: 0,
    };
    let key = &start_edit(&mut wizard, &fixture, existing.clone())?;
    assert!(wizard.editing(&existing.id));
    assert!(!wizard.busy());
    field(&mut wizard, &fixture, key, "tab-prev", "")?;
    field(
        &mut wizard,
        &fixture,
        key,
        "query",
        "unfinished draft secret",
    )?;
    wizard.back(&fixture.db, key)?;
    let parked = field(&mut wizard, &fixture, key, "park", "")?;
    assert!(matches!(parked.as_slice(), [Outcome::Dismiss(id)] if id == key));
    let second = wizard.edit(&fixture.db, existing.clone())?;
    assert!(matches!(second.as_slice(), [Outcome::Show(other)] if other == key));
    let resumed = wizard.page(key).unwrap();
    assert_eq!(resumed.step, 0);
    assert_eq!(
        resumed.field("query").unwrap().value,
        "unfinished draft secret"
    );
    assert_eq!(wizard.cards().len(), 1);
    let saved: i64 = fixture
        .db
        .query_row("SELECT count(*) FROM workflow_tasks", [], |r| r.get(0))?;
    assert_eq!(saved, 0);
    wizard.back(&fixture.db, key)?;
    field(&mut wizard, &fixture, key, "discard", "")?;
    field(&mut wizard, &fixture, key, "close", "")?;
    assert!(!wizard.editing(&existing.id));
    assert!(wizard.cards().is_empty());
    assert!(wizard.page(key).is_none());
    assert!(!fixture.open()?.editing(&existing.id));
    Ok(())
}

#[test]
fn early_entry_is_selected_by_path_and_survives_manifest_reordering() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.source.join("launcher.exe"), b"launcher")?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    while wizard.page(&key).unwrap().field("entry-file-0").is_none() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.busy());
    let picker = wizard.page(&key).unwrap();
    assert!(picker.field("entry-path").is_none());
    assert!(!picker.tabs);
    assert!(picker.field("entry-file-2").is_none());
    let original = picker.field("entry-file-0").unwrap().detail.clone();
    field(&mut wizard, &fixture, &key, "entry-file-0", "")?;
    field(&mut wizard, &fixture, &key, "step-3", "")?;
    let early = wizard.page(&key).unwrap();
    assert!(!early.accepts(early.revision, "art-next", ""));
    let selected = early.field("entry-path-info-0").unwrap().detail.clone();
    assert_eq!(selected, original);
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let ready = wizard.page(&key).unwrap();
    assert_eq!(ready.field("entry-path-info-0").unwrap().detail, selected);
    assert!(ready.accepts(ready.revision, "confirm", ""));
    Ok(())
}

#[test]
fn exe_hint_stays_with_its_directory_and_stale_cancel_cannot_erase_the_task() -> Result<()> {
    let f = Fixture::new()?;
    fs::create_dir(f.source.join("bin"))?;
    fs::write(f.source.join("bin/Run.EXE"), b"launch")?;
    for (hint, selected) in [
        ("bin/Run.EXE", true),
        ("../outside.exe", false),
        ("bin/gone.exe", false),
    ] {
        let mut w = f.open()?;
        let mut pick = folder(f.source.clone());
        pick.entry_hint = Some(hint.into());
        let draft_key = shown(w.add_from(&f.db, pick)?);
        field(&mut w, &f, &draft_key, "mode", "1")?;
        let out = field(&mut w, &f, &draft_key, "start", "")?;
        let [Outcome::Show(key)] = out.as_slice() else {
            panic!("expected task")
        };
        event(&mut w, &f, register)?;
        let initial = w.page(key).unwrap();
        assert_eq!(initial.tabs, !hint.starts_with(".."));
        field(&mut w, &f, key, "cancel-import", "")?;
        let prompt = w.page(key).unwrap();
        assert_eq!(prompt.cursor, "continue-import");
        assert!(prompt.import.is_some());
        while w.busy() {
            event(&mut w, &f, register)?;
        }
        let refreshed = w.page(key).unwrap();
        assert!(refreshed.field("confirm-cancel").is_some());
        assert_ne!(refreshed.revision, prompt.revision);
        assert!(w
            .field(
                &f.db,
                key,
                prompt.revision,
                "confirm-cancel",
                "".into(),
                register
            )?
            .is_empty());
        assert!(w.has_card(key) && !w.busy());
        w.back(&f.db, key)?;
        assert!(w
            .field(
                &f.db,
                key,
                prompt.revision,
                "confirm-cancel",
                "".into(),
                register
            )?
            .is_empty());
        assert!(!w.busy());
        let ready = w.page(key).unwrap();
        assert_eq!(ready.tabs, selected, "{hint}");
        if selected {
            field(&mut w, &f, key, "step-3", "")?;
            assert_eq!(
                w.page(key)
                    .unwrap()
                    .field("entry-path-info-0")
                    .unwrap()
                    .detail,
                hint
            );
        } else {
            assert!(ready.field("entry-file-1").is_some());
        }
        field(&mut w, &f, key, "cancel-import", "")?;
        field(&mut w, &f, key, "confirm-cancel", "")?;
        while w.busy() {
            event(&mut w, &f, register)?;
        }
        assert!(w.page(key).is_none());
        assert!(f.source.join("bin/Run.EXE").exists());
    }
    Ok(())
}

#[test]
fn unrecognized_entry_can_only_come_from_a_page_of_the_sealed_manifest() -> Result<()> {
    let f = Fixture::new()?;
    fs::remove_file(f.source.join("起動.exe"))?;
    for i in 0..35 {
        fs::write(f.source.join(format!("file{i:02}")), b"data")?;
    }
    let mut w = f.open()?;
    let key = start_copy(&mut w, &f)?;
    while w.busy() {
        event(&mut w, &f, register)?;
    }
    let page = w.page(&key).unwrap();
    assert_eq!(
        page.fields
            .iter()
            .filter(|field| field.key.starts_with("entry-file-"))
            .count(),
        32
    );
    assert!(!page.accepts(page.revision, "entry-file-33", ""));
    assert!(!page.accepts(page.revision, "entry-path", "../escape"));
    field(&mut w, &f, &key, "runner", "1")?;
    field(&mut w, &f, &key, "entries-next", "")?;
    field(&mut w, &f, &key, "entry-file-33", "")?;
    field(&mut w, &f, &key, "step-3", "")?;
    let preview = w.page(&key).unwrap();
    assert_eq!(preview.field("entry-path-info-0").unwrap().detail, "file33");
    assert_eq!(preview.field("runtime").unwrap().value, "Linux 本地");
    assert!(preview.field("destination").is_none());
    reach_confirm(&mut w, &f, &key)?;
    field(&mut w, &f, &key, "confirm", "")?;
    while w.busy() {
        event(&mut w, &f, register)?;
    }
    assert_eq!(f.count()?, 1);
    Ok(())
}

#[test]
fn single_file_progress_has_a_total_without_preflight_and_no_stale_actions() -> Result<()> {
    let f = Fixture::new()?;
    let input = f.source.join("起動.exe");
    let bytes = 5 * 1024 * 1024;
    fs::OpenOptions::new()
        .write(true)
        .open(&input)?
        .set_len(bytes)?;
    let mut w = f.open()?;
    let draft_key = shown(w.add_from(&f.db, file(input))?);
    field(&mut w, &f, &draft_key, "mode", "1")?;
    let out = field(&mut w, &f, &draft_key, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected task")
    };
    let mut received = false;
    while w.busy() {
        let revision = w.page(key).unwrap().revision;
        if matches!(event(&mut w, &f, register)?.as_slice(), [Outcome::Progress(k)] if k == key) {
            let page = w.page(key).unwrap();
            assert_eq!(page.revision, revision);
            let header = page.import.unwrap();
            assert_eq!(header.total, Some(bytes));
            assert!(header.done.is_some_and(|n| n > 0 && n <= bytes));
            assert!(w.import_tile_task(key).is_none());
            assert!(w.import_tile(key).is_none());
            received = true;
        }
    }
    assert!(received);
    assert_eq!(w.page(key).unwrap().import.unwrap().done, Some(bytes));
    Ok(())
}

#[test]
fn copy_and_editor_are_independent_until_review() -> Result<()> {
    for multi in [false, true] {
        let fixture = Fixture::new()?;
        if multi {
            fs::write(fixture.source.join("launcher.exe"), b"launcher")?;
        }
        let mut wizard = fixture.open()?;
        let key = start_copy(&mut wizard, &fixture)?;
        // Discovery can arrive before creation. Wait for the actual transition.
        while wizard.page(&key).unwrap().import.as_ref().unwrap().step == 0 {
            event(&mut wizard, &fixture, register)?;
        }
        let waiting = wizard.page(&key).unwrap();
        assert!(!waiting.tabs && waiting.progress.is_empty());
        assert_eq!(waiting.import.as_ref().unwrap().step, 1);
        assert!(waiting.field("query").is_none());
        while wizard.page(&key).unwrap().field("entry-file-0").is_none() {
            event(&mut wizard, &fixture, register)?;
        }
        field(&mut wizard, &fixture, &key, "entry-file-0", "")?;
        let pending = wizard.page(&key).unwrap();
        assert_eq!(pending.import.as_ref().unwrap().step, 2);
        assert!(pending.tabs && pending.field("search-vndb").is_some());
        assert!(!pending.accepts(pending.revision, "art-next", ""));
        field(&mut wizard, &fixture, &key, "step-1", "")?;
        field(&mut wizard, &fixture, &key, "name", "已编辑")?;
        let open = wizard.page(&key).unwrap();
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let ready = wizard.page(&key).unwrap();
        assert_eq!(ready.id, open.id);
        assert!(open.preserves_edit(&ready, "maker"));
        field(&mut wizard, &fixture, &key, "maker", "制作方")?;
        let page = wizard.page(&key).unwrap();
        assert_eq!(page.field("name").unwrap().value, "已编辑");
        field(&mut wizard, &fixture, &key, "step-3", "")?;
        let preview = wizard.page(&key).unwrap();
        assert_eq!(preview.game_preview.as_ref().unwrap().title, "已编辑");
        assert!(preview.field("destination").is_none());
        assert!(!preview.accepts(preview.revision, "destination", "../任意目录"));
        assert_eq!(preview.field("choose-entry").is_some(), multi);
        if multi {
            field(&mut wizard, &fixture, &key, "choose-entry", "")?;
            let entries = wizard.page(&key).unwrap();
            let exe = entries
                .fields
                .iter()
                .find(|f| f.detail == "起動.exe")
                .unwrap();
            field(&mut wizard, &fixture, &key, &exe.key, "")?;
            assert_eq!(wizard.page(&key).unwrap().step, 3);
        }
        field(&mut wizard, &fixture, &key, "art-next", "")?;
        assert_eq!(fixture.count()?, 0);
        field(&mut wizard, &fixture, &key, "confirm", "")?;
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        assert!(fixture.library.join("OTHER/已编辑/起動.exe").exists());
    }
    Ok(())
}

#[test]
fn numbering_needs_a_leaf_conflict_and_rechecks_the_original_after_races() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    wizard.back(&fixture.db, &key)?;
    field(&mut wizard, &fixture, &key, "tab-prev", "")?;
    let location = wizard.page(&key).unwrap();
    assert!(location.field("destination").is_none());
    assert!(location.field("suffix-folder").is_none());
    let base = "Story (2024)";
    field(&mut wizard, &fixture, &key, "step-1", "")?;
    field(&mut wizard, &fixture, &key, "name", base)?;
    field(&mut wizard, &fixture, &key, "art-next", "")?;
    assert!(wizard.page(&key).unwrap().field("suffix-folder").is_none());
    let category = fixture.library.join("OTHER");
    assert!(!category.exists());
    fs::create_dir_all(category.join("STORY (2024)"))?;
    fs::write(category.join("story (2024) (2)"), b"keep")?;
    let reserved = category.join("Story (2024) (3)");
    wizard.set_protected_roots(vec![reserved.clone()])?;
    for n in [4, 5] {
        field(&mut wizard, &fixture, &key, "confirm", "")?;
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let page = wizard.page(&key).unwrap();
        let next = format!("{base} ({n})");
        assert_eq!(page.field("suffix-folder").unwrap().detail, next);
        assert!(!category.join(&next).exists());
        field(&mut wizard, &fixture, &key, "suffix-folder", "")?;
        assert!(wizard.page(&key).unwrap().field("suffix-folder").is_none());
        if n == 4 {
            fs::create_dir(category.join(next))?;
        }
    }
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert_eq!(fixture.count()?, 1);
    assert!(category.join("Story (2024) (5)/起動.exe").is_file());
    assert_eq!(fs::read(category.join("story (2024) (2)"))?, b"keep");
    assert!(!reserved.exists());
    Ok(())
}

#[test]
fn reserved_leaf_without_a_disk_entry_can_be_numbered_but_category_cannot() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    for (path, expected) in [("OTHER/作品", true), ("OTHER", false)] {
        wizard.set_protected_roots(vec![fixture.library.join(path)])?;
        field(&mut wizard, &fixture, &key, "confirm", "")?;
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        assert_eq!(
            wizard.page(&key).unwrap().field("suffix-folder").is_some(),
            expected
        );
    }
    assert!(!fixture.library.join("OTHER").exists());
    Ok(())
}

#[test]
fn protected_source_and_newly_reserved_target_are_rejected_before_publication() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    wizard.set_protected_roots(vec![fixture.source.clone()])?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(fixture.source.join("起動.exe")))?);
    assert!(field(&mut wizard, &fixture, &draft_key, "start", "").is_err());
    assert!(!wizard.busy());
    wizard.cancel(&fixture.db, &draft_key)?;
    wizard.set_protected_roots(Vec::new())?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    wizard.set_protected_roots(vec![fixture.library.join("OTHER/作品")])?;
    for _ in 0..10 {
        if !wizard.busy() {
            break;
        }
        event(&mut wizard, &fixture, register)?;
    }
    assert!(!wizard.busy());
    assert!(wizard.page(&key).unwrap().error.contains("冲突"));
    assert_eq!(fixture.count()?, 0);
    assert!(!fixture.library.join("OTHER/作品").exists());
    assert!(fixture.source.join("起動.exe").exists());
    Ok(())
}

#[test]
fn an_unregistered_source_already_at_the_destination_requires_a_new_folder() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = fixture.library.join("OTHER/作品");
    fs::create_dir_all(&original)?;
    fs::write(original.join("start.exe"), b"original")?;
    let mut wizard = fixture.open()?;
    let key = shown(wizard.add_from(&fixture.db, folder(original.clone()))?);
    field(&mut wizard, &fixture, &key, "start", "")?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert_eq!(fixture.count()?, 0);
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.field("suffix-folder").unwrap().detail, "作品 (2)");
    field(&mut wizard, &fixture, &key, "suffix-folder", "")?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert_eq!(fixture.count()?, 1);
    assert_eq!(fs::read(original.join("start.exe"))?, b"original");
    assert_eq!(
        fs::read(fixture.library.join("OTHER/作品 (2)/start.exe"))?,
        b"original"
    );
    Ok(())
}

#[test]
fn independent_single_files_in_one_directory_do_not_reserve_the_parent() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    fs::write(fixture.source.join("別.exe"), b"same directory")?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(fixture.source.join("起動.exe")))?);
    let result = field(&mut wizard, &fixture, &draft_key, "start", "")?;
    let [Outcome::Show(first)] = result.as_slice() else {
        panic!("missing import page");
    };
    reach_confirm(&mut wizard, &fixture, first)?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(fixture.source.join("別.exe")))?);
    let second = shown(field(&mut wizard, &fixture, &draft_key, "start", "")?);
    reach_confirm(&mut wizard, &fixture, &second)?;
    assert_eq!(wdeck_storage::list(&fixture.db)?.len(), 2);
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

fn move_fixture() -> Result<(Fixture, Vec<PathBuf>)> {
    let mut fixture = Fixture::new()?;
    let downloads = fixture.source.parent().unwrap().join("Downloads");
    fs::create_dir(&downloads)?;
    let game = downloads.join("作品");
    fs::rename(&fixture.source, &game)?;
    fixture.source = game;
    let games = downloads.parent().unwrap().join("Games");
    fs::rename(&fixture.library, &games)?;
    fixture.library = games.clone();
    Ok((fixture, vec![downloads, games]))
}

#[test]
fn unmanaged_metadata_edit_cannot_claim_a_standard_looking_path() -> Result<()> {
    let (mut fixture, roots) = move_fixture()?;
    fs::create_dir(fixture.library.join("VN"))?;
    let location = fixture.library.join("VN/作品");
    fs::rename(&fixture.source, &location)?;
    fixture.source = location.clone();
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let original = fixture.installation()?;
    let result = wizard.edit(&fixture.db, original.clone())?;
    let [Outcome::Show(key)] = result.as_slice() else {
        panic!("missing edit")
    };
    field(&mut wizard, &fixture, key, "category", "1")?;
    field(&mut wizard, &fixture, key, "art-next", "")?;
    let outcomes = field(&mut wizard, &fixture, key, "confirm", "")?;
    let [Outcome::Published(game)] = outcomes.as_slice() else {
        panic!("missing update")
    };
    assert_eq!(game.root, location);
    assert_eq!(game.id, original.id);
    assert_eq!(game.category, "RPG");
    assert!(game.managed.is_none() && !wizard.busy());
    assert!(!fixture.library.join("RPG").exists());
    Ok(())
}

#[test]
#[ignore = "requires an isolated Linux PID namespace for occupancy checks"]
fn managed_moves_preserve_identity_across_categories_and_recover_after_rename() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots.clone())?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let read = || -> Result<Installation> {
        let data: String = fixture
            .db
            .query_row("SELECT data FROM installations", [], |r| r.get(0))?;
        Ok(serde_json::from_str(&data)?)
    };
    let original = read()?;
    assert!(original.managed_location());
    for (i, category) in ["VN", "RPG", "OTHER"].into_iter().enumerate() {
        let game = read()?;
        wizard.set_protected_roots(vec![game.root.clone()])?;
        let result = wizard.edit(&fixture.db, game.clone())?;
        let [Outcome::Show(id)] = result.as_slice() else {
            panic!("missing edit")
        };
        let index = wdeck_protocol::GAME_CATEGORIES
            .iter()
            .position(|(code, _)| *code == category)
            .unwrap();
        field(&mut wizard, &fixture, id, "category", &index.to_string())?;
        field(&mut wizard, &fixture, id, "art-next", "")?;
        field(&mut wizard, &fixture, id, "confirm", "")?;
        let target = fixture.library.join(category).join("作品");
        assert!(wizard.move_confirmation(id, "confirm-move").is_some());
        assert!(game.root.is_dir() && !target.exists());
        assert_eq!(read()?, game);
        let approval = wizard.page(id).unwrap().revision;
        field(&mut wizard, &fixture, id, "confirm-move", "")?;
        wizard.field(
            &fixture.db,
            id,
            approval,
            "confirm-move",
            String::new(),
            register,
        )?;
        assert!(wizard.relocating(&game.id));
        if i == 1 {
            // A complete rename with an interrupted library transaction must be
            // reconciled using persisted evidence, never replayed.
            while wizard.busy() {
                event(&mut wizard, &fixture, |_, _, _| {
                    anyhow::bail!("interrupted transaction")
                })?;
            }
            assert_eq!(read()?, game);
            assert!(target.is_dir() && !game.root.exists());
            drop(wizard);
            wizard = Workflow::open_with_roots(
                &fixture.db,
                fixture.library.clone(),
                fixture.art.clone(),
                vec![game.root.clone()],
                wdeck_storage::MoveRoots::new(roots.clone())?,
            )?;
        }
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let next = read()?;
        assert_eq!(
            next.root,
            target,
            "{:?}",
            wizard.page(id).map(|p| (p.note, p.error))
        );
        assert_eq!(next.category, category);
        assert_eq!(next.position_version, i as u64 + 1);
        assert_eq!(next.entry, Path::new("起動.exe"));
        assert_eq!(next.origin, original.origin);
        assert_eq!(next.id, original.id);
        assert!(next.managed_location() && next.root.join(&next.entry).is_file());
        assert_eq!(fixture.count()?, 1);
    }
    Ok(())
}

fn publish_default(
    wizard: &mut Workflow,
    fixture: &Fixture,
    source: PickedPath,
) -> Result<Installation> {
    let draft_key = shown(wizard.add_from(&fixture.db, source)?);
    publish_selected(wizard, fixture, &draft_key)
}

fn publish_selected(wizard: &mut Workflow, fixture: &Fixture, key: &str) -> Result<Installation> {
    let out = field(wizard, fixture, key, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("missing task")
    };
    reach_confirm(wizard, fixture, key)?;
    field(wizard, fixture, key, "confirm", "")?;
    let mut published = None;
    while wizard.busy() {
        for out in event(wizard, fixture, register)? {
            if let Outcome::Published(game) = out {
                published = Some(*game);
            }
        }
    }
    Ok(published.unwrap())
}

#[test]
fn a_single_exe_owns_only_its_new_directory() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    fs::write(fixture.source.join("extra.exe"), b"unselected")?;
    let game = publish_default(&mut wizard, &fixture, file(fixture.source.join("起動.exe")))?;
    assert!(game.managed_location() && game.verify_origin());
    assert_eq!(game.entry, Path::new("起動.exe"));
    assert!(game.root.join(&game.entry).is_file());
    assert_eq!(fs::read_dir(&game.root)?.count(), 1);
    assert_eq!(fs::read_dir(&fixture.source)?.count(), 2);
    wizard.set_move_roots(roots)?;
    assert!(wizard.relocate(&fixture.db, game).is_err());
    assert!(!wizard.busy() && fixture.source.exists());
    Ok(())
}

#[test]
#[ignore = "uses isolated Linux PID namespace for occupancy checks"]
fn relocate_preserves_installation_id_and_can_cancel_before_move() -> Result<()> {
    use wdeck_storage::{ImportMode, JobState, SourceKind};

    let (mut fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    let old_library = fixture.source.parent().unwrap().join("old-library");
    fs::create_dir(&old_library)?;
    wizard.set_root(old_library)?;
    let mut game = publish_default(&mut wizard, &fixture, folder(fixture.source.clone()))?;
    // Simulate an older unmanaged row backed by a real directory publication.
    game.managed = None;
    fixture.db.execute(
        "UPDATE installations SET data = ?1 WHERE id = ?2",
        params![serde_json::to_string(&game)?, game.id.to_string()],
    )?;
    fixture.source = game.root.clone();
    wizard.set_root(fixture.library.clone())?;
    wizard.set_protected_roots(vec![game.root.clone()])?;
    wizard.set_move_roots(roots.clone())?;
    for cancel in [true, false] {
        let out = wizard.relocate(&fixture.db, game.clone())?;
        let [Outcome::Show(key)] = out.as_slice() else {
            panic!("missing relocation")
        };
        assert!(wizard.relocating(&game.id));
        if cancel {
            let created = wizard.events().recv_timeout(Duration::from_secs(5))?;
            wizard.handle(&fixture.db, created, register)?;
            drop(wizard);
            let pending = wdeck_storage::list(&fixture.db)?
                .into_iter()
                .find(|job| job.plan.mode == ImportMode::Move && job.state == JobState::Pending)
                .unwrap();
            fixture.db.execute(
                "UPDATE workflow_tasks SET data = json_remove(data, '$.source_directory')
                 WHERE task_key = ?1",
                [key],
            )?;
            fixture.db.execute(
                "UPDATE storage_jobs SET plan = json_remove(plan, '$.source_kind') WHERE id = ?1",
                [pending.id.to_string()],
            )?;
            wizard = fixture.open()?;
            wizard.set_move_roots(roots.clone())?;
            wizard.set_protected_roots(vec![game.root.clone()])?;
            assert!(!wizard.busy());
            assert_eq!(
                wdeck_storage::load(&fixture.db, pending.id)?
                    .unwrap()
                    .source_kind,
                Some(SourceKind::Directory)
            );
            field(&mut wizard, &fixture, key, "retry", "")?;
        }
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let page = wizard.page(key).unwrap();
        assert_eq!(page.primary, "confirm", "{}", page.error);
        assert!(!page.accepts(page.revision, "back", ""));
        field(&mut wizard, &fixture, key, "confirm", "")?;
        assert!(fixture.source.exists());
        if cancel {
            wizard.cancel(&fixture.db, key)?;
            while wizard.busy() {
                event(&mut wizard, &fixture, register)?;
            }
            assert!(fixture.source.exists() && !wizard.relocating(&game.id));
        } else {
            field(&mut wizard, &fixture, key, "confirm-move", "")?;
            while wizard.busy() {
                event(&mut wizard, &fixture, register)?;
            }
            assert!(
                !wizard.relocating(&game.id),
                "{}",
                wizard.page(key).unwrap().error
            );
            let data: String = fixture.db.query_row(
                "SELECT data FROM installations WHERE id=?1",
                [game.id.to_string()],
                |r| r.get(0),
            )?;
            let moved: Installation = serde_json::from_str(&data)?;
            assert_eq!(fixture.count()?, 1);
            assert_eq!(moved.origin, game.origin);
            assert_eq!(moved.entry, Path::new("起動.exe"));
            assert_eq!(moved.root, fixture.library.join("OTHER/作品"));
            assert!(moved.root.join(&moved.entry).is_file() && !fixture.source.exists());
            assert!(moved.managed_location());
        }
    }
    Ok(())
}

#[test]
#[ignore = "uses isolated Linux PID namespace for occupancy checks"]
fn classified_conflict_never_replaces_and_source_removal_is_separate() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots.clone())?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    let target = fixture.library.join("OTHER/作品");
    fs::create_dir_all(&target)?;
    fs::write(target.join("old"), b"old")?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let old = wizard.page(&key).unwrap();
    assert!(!old.accepts(old.revision, "replace", ""));
    assert!(target.join("old").exists());
    let retained = fixture._temp.path().join("preserved");
    fs::rename(&target, &retained)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert_eq!(fs::read(retained.join("old"))?, b"old");
    assert!(target.join("起動.exe").exists() && !target.join("old").exists());
    assert!(fixture.source.exists());
    assert!(wizard.page(&key).is_none());
    assert!(wizard.import_tile(&key).is_none());
    // Only a legacy, explicitly opened completion page offers retirement.
    let job = wdeck_storage::list(&fixture.db)?.pop().unwrap();
    let mut legacy = serde_json::json!({
        "id": job.id, "revision": 1, "source": fixture.source, "source_directory": true,
        "mode": "copy", "root": fixture.library, "entry": "起動.exe", "runner": "proton",
        "name": "作品", "destination_name": "作品", "maker": "", "art": {}, "hidden": false,
        "step": "Done"
    });
    legacy["existing"] = serde_json::Value::Null;
    fixture.db.execute(
        "INSERT INTO workflow_tasks VALUES (?1, ?2)",
        params![key, legacy.to_string()],
    )?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let done = wizard.page(&key).unwrap();
    assert_eq!(done.cursor, "close");
    assert!(wizard.import_tile(&key).is_none());
    assert!(!done.accepts(done.revision, "trash", ""));
    field(&mut wizard, &fixture, &key, "review-trash", "")?;
    let choice = wizard.page(&key).unwrap();
    wizard.back(&fixture.db, &key)?;
    wizard.field(
        &fixture.db,
        &key,
        choice.revision,
        "trash",
        String::new(),
        register,
    )?;
    assert!(fixture.source.exists() && !wizard.busy());
    field(&mut wizard, &fixture, &key, "review-trash", "")?;
    fixture.db.execute_batch(
        "CREATE TRIGGER reject_transition BEFORE UPDATE ON workflow_tasks BEGIN
             SELECT RAISE(ABORT, 'synthetic retirement transition failure');
         END;",
    )?;
    let trash = wizard.page(&key).unwrap();
    assert!(trash.accepts(trash.revision, "trash", ""));
    assert!(field(&mut wizard, &fixture, &key, "trash", "").is_err());
    assert!(!wizard.busy());
    assert_eq!(wizard.page(&key).unwrap(), trash);
    assert!(fixture.source.exists() && target.join("起動.exe").exists());
    fixture.db.execute_batch("DROP TRIGGER reject_transition")?;
    field(&mut wizard, &fixture, &key, "trash", "")?;
    while wizard.busy() {
        assert!(wizard.import_tile(&key).is_none());
        event(&mut wizard, &fixture, register)?;
    }
    assert!(!fixture.source.exists() && target.join("起動.exe").exists());
    assert_eq!(
        fs::read_dir(fixture._temp.path().join(".local/share/Trash/files"))?.count(),
        1
    );
    Ok(())
}

#[test]
fn replacement_interruption_is_reviewable_and_restorable_without_the_workflow_row() -> Result<()> {
    use wdeck_storage as storage;

    const CRASH_ROOT: &str = "WDECK_FLOW_TEST_CRASH_ROOT";
    const CRASH_JOB: &str = "WDECK_FLOW_TEST_CRASH_JOB";
    if let Some(root) = std::env::var_os(CRASH_ROOT).map(PathBuf::from) {
        assert!(root.starts_with(std::env::temp_dir()));
        let db = Connection::open(root.join("core.sqlite"))?;
        db.execute_batch("PRAGMA synchronous=FULL")?;
        let job = storage::load(&db, Uuid::parse_str(&std::env::var(CRASH_JOB)?)?)?.unwrap();
        let roots = storage::MoveRoots::new(vec![root.join("Downloads"), root.join("Games")])?;
        let cancel = storage::Cancellation::default();
        let approved = storage::replacement_candidate(&job, &cancel, &[], &roots)?;
        let verified = storage::verify_replacement(&job, &cancel, &[], &roots, &approved)?;
        let prepared = storage::prepare_publication(&job, verified, &cancel)?;
        let authorized = storage::begin_operation(&db, prepared)?;
        let target = job
            .plan
            .library_root
            .join(job.plan.destination.as_ref().unwrap());
        let _ = storage::execute_operation(authorized, || {
            if !target.try_exists()? {
                // The old directory has moved. The new one has not been published.
                std::process::exit(86);
            }
            Ok(())
        });
        panic!("the child did not reach the interruption point");
    }

    let (fixture, roots) = move_fixture()?;
    let open = || {
        Workflow::open_with_roots(
            &fixture.db,
            fixture.library.clone(),
            fixture.art.clone(),
            Vec::new(),
            storage::MoveRoots::new(roots.clone())?,
        )
    };
    let mut wizard = open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    let target = fixture.library.join("OTHER/作品");
    fs::create_dir_all(&target)?;
    fs::write(target.join("previous"), b"existing directory")?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let job = storage::list(&fixture.db)?.pop().unwrap();
    drop(wizard);
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "replacement_interruption_is_reviewable_and_restorable_without_the_workflow_row",
        ])
        .env(CRASH_ROOT, fixture._temp.path())
        .env(CRASH_JOB, job.id.to_string())
        .status()?;
    assert_eq!(status.code(), Some(86));
    assert!(!target.exists());
    let intents = storage::pending_operations(&fixture.db)?;
    assert_eq!(intents.len(), 1);
    let trash = fixture._temp.path().join(".local/share/Trash/files");
    let backup = fs::read_dir(&trash)?.next().unwrap()?.path();
    assert_eq!(fs::read(backup.join("previous"))?, b"existing directory");
    fixture
        .db
        .execute("DELETE FROM workflow_tasks WHERE task_key=?", [&key])?;

    let mut wizard = open()?;
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("orphan was registered")
        })?;
    }
    assert!(wizard
        .cards()
        .iter()
        .any(|card| card.id == key && card.attention));
    let mut overlapping = fixture.installation()?;
    overlapping.root = target.clone();
    assert!(wizard.reserves_install(&overlapping));
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.page(&key).is_some());
    field(&mut wizard, &fixture, &key, "operation-check", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("orphan was registered")
        })?;
    }
    assert_eq!(storage::pending_operations(&fixture.db)?, intents);
    fixture
        .db
        .execute("DELETE FROM storage_jobs WHERE id=?", [job.id.to_string()])?;

    fs::write(&target, b"new unrelated occupant")?;
    field(&mut wizard, &fixture, &key, "operation-check", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let conflict = wizard.page(&key).unwrap();
    assert!(!conflict.accepts(conflict.revision, "operation-review-restore", ""));
    assert_eq!(fs::read(&target)?, b"new unrelated occupant");
    assert_eq!(fs::read(backup.join("previous"))?, b"existing directory");
    fs::remove_file(&target)?;
    drop(wizard);

    let mut wizard = open()?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    field(&mut wizard, &fixture, &key, "operation-review-restore", "")?;
    let confirm = wizard.page(&key).unwrap();
    assert!(confirm.accepts(confirm.revision, "operation-restore", ""));
    field(&mut wizard, &fixture, &key, "operation-restore", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("restore registered a game")
        })?;
    }
    assert_eq!(fs::read(target.join("previous"))?, b"existing directory");
    assert!(!target.join("起動.exe").exists());
    assert!(storage::pending_operations(&fixture.db)?.is_empty());
    assert!(wizard.page(&key).is_none());
    assert_eq!(fixture.count()?, 0);
    assert!(!open()?.reserves_install(&overlapping));
    Ok(())
}

#[test]
fn completed_rename_with_stale_protection_remains_reviewable_until_rechecked() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wdeck_storage::pending_operations(&fixture.db)?.is_empty() {
        event(&mut wizard, &fixture, register)?;
    }
    // Leave all post-authorization messages queued until protection changes.
    let entry = fixture.library.join("OTHER/作品/起動.exe");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entry.is_file() {
        anyhow::ensure!(
            Instant::now() < deadline,
            "publication did not rename files"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    wizard.set_protected_roots(vec![fixture._temp.path().join("another-installation")])?;
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("stale report registered a game")
        })?;
    }
    assert!(wizard.events().is_empty() && !wizard.busy());
    assert_eq!(fixture.count()?, 0);
    assert_eq!(wdeck_storage::pending_operations(&fixture.db)?.len(), 1);
    assert_eq!(
        pending_tile(&wizard, &key).kind,
        GameTaskKind::ImportPending
    );
    field(&mut wizard, &fixture, &key, "operation-check", "")?;
    let retry = pending_tile(&wizard, &key);
    assert_eq!(retry.kind, GameTaskKind::Importing);
    assert_eq!(retry.detail, "正在核对文件位置");
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert_eq!(fixture.count()?, 1);
    assert!(wizard.import_tile(&key).is_none());
    assert!(wdeck_storage::pending_operations(&fixture.db)?.is_empty());
    Ok(())
}

fn check_move_plan(wizard: &mut Workflow, fixture: &Fixture, key: &str) -> Result<()> {
    let draft = wizard.page(key).unwrap();
    assert!(!draft.accepts(draft.revision, "mode", "3"));
    assert!(draft.accepts(draft.revision, "start", ""));
    field(wizard, fixture, key, "plan-check", "")?;
    event(wizard, fixture, register)?;
    let checked = wizard.page(key).unwrap();
    assert!(
        checked.accepts(checked.revision, "mode", "3"),
        "{checked:?}"
    );
    Ok(())
}

#[test]
fn a_replaced_directory_cannot_use_the_original_move_preview() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let key = shown(wizard.add_from(&fixture.db, folder(fixture.source.clone()))?);
    check_move_plan(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "mode", "3")?;
    let original = fixture.source.with_file_name("Original");
    fs::rename(&fixture.source, &original)?;
    fs::create_dir(&fixture.source)?;
    fs::write(fixture.source.join("起動.exe"), b"unselected replacement")?;
    field(&mut wizard, &fixture, &key, "start", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let job = wdeck_storage::list(&fixture.db)?.pop().unwrap();
    assert_eq!(job.issue, Some(wdeck_storage::Issue::SourceChanged));
    assert!(job.prepared.is_none());
    assert_eq!(fixture.count()?, 0);
    assert!(original.is_dir() && fixture.source.is_dir());
    assert!(!fixture.library.join("OTHER/作品").exists());
    Ok(())
}

fn start_move(wizard: &mut Workflow, fixture: &Fixture) -> Result<String> {
    let draft_key = shown(wizard.add_from(&fixture.db, folder(fixture.source.clone()))?);
    check_move_plan(wizard, fixture, &draft_key)?;
    field(wizard, fixture, &draft_key, "mode", "3")?;
    assert_eq!(draft_mode(wizard, &draft_key), 3);
    let out = field(wizard, fixture, &draft_key, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected move draft")
    };
    reach_confirm(wizard, fixture, key)?;
    Ok(key.clone())
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn explicit_move_requires_two_fresh_confirmations_and_preserves_inode() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots.clone())?;
    let key = start_move(&mut wizard, &fixture)?;
    let original = fs::metadata(fixture.source.join("起動.exe"))?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.primary, "confirm-move");
    assert!(page.note.contains("旧路径将失效"));
    let saved: String = fixture.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key = ?1",
        [&key],
        |row| row.get(0),
    )?;
    let saved: serde_json::Value = serde_json::from_str(&saved)?;
    assert_eq!(saved["step"], "Metadata");
    assert_eq!(saved["mode"], "move");
    assert_eq!(
        wdeck_storage::list(&fixture.db)?[0].state,
        wdeck_storage::JobState::Ready
    );
    let target = fixture.library.join("OTHER/作品");
    for (prefix, expected) in [("move-source-", &fixture.source), ("move-target-", &target)] {
        let chunks: Vec<_> = page
            .fields
            .iter()
            .filter(|field| field.key.starts_with(prefix))
            .collect();
        assert!(!chunks.is_empty());
        assert!(chunks.iter().all(|field| field.disabled));
        let displayed: String = chunks
            .iter()
            .flat_map(|field| [field.detail.as_str(), field.value.as_str()])
            .collect();
        assert_eq!(displayed, expected.to_string_lossy());
    }
    assert!(!target.exists());
    assert!(!fixture.library.join(".wdeck-staging").exists());

    drop(wizard);
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    assert!(wizard.page(&key).unwrap().field("art-next").is_some());
    assert!(wizard
        .field(
            &fixture.db,
            &key,
            page.revision,
            "confirm-move",
            String::new(),
            register
        )?
        .is_empty());
    assert!(fixture.source.is_dir());
    field(&mut wizard, &fixture, &key, "art-next", "")?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "back", "")?;
    assert_eq!(wizard.page(&key).unwrap().primary, "confirm");
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    let mut outcomes = Vec::new();
    while wizard.busy() {
        outcomes.extend(event(&mut wizard, &fixture, register)?);
    }
    outcomes.retain(|out| !matches!(out, Outcome::Progress(_)));
    assert!(
        matches!(
            outcomes.as_slice(),
            [Outcome::Published(_), Outcome::Notify(_)]
        ),
        "{outcomes:?}"
    );
    let moved = fs::metadata(target.join("起動.exe"))?;
    assert_eq!(
        (moved.dev(), moved.ino(), moved.mode()),
        (original.dev(), original.ino(), original.mode())
    );
    assert!(!fixture.source.exists());
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn move_refuses_a_working_directory_and_watched_changes_after_verification() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    fs::create_dir(fixture.source.join("save"))?;
    let nested = fixture.source.join("save/slot.dat");
    fs::write(&nested, b"previous save")?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let key = start_move(&mut wizard, &fixture)?;
    let mut other = Command::new("/bin/sh")
        .args(["-c", "read line || :"])
        .current_dir(&fixture.source)
        .stdin(Stdio::piped())
        .spawn()?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("occupied source moved")
        })?;
    }
    assert!(
        wizard.page(&key).unwrap().error.contains("请先关闭"),
        "{:?}",
        wizard.page(&key).unwrap().error
    );
    assert!(fixture.source.is_dir());
    drop(other.stdin.take());
    assert!(other.wait()?.success());

    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    let verified = wizard.events().recv_timeout(Duration::from_secs(5))?;
    fs::write(nested, b"changed after the worker returned")?;
    wizard.handle(&fixture.db, verified, |_, _, _| {
        panic!("changed source moved")
    })?;
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("changed source moved")
        })?;
    }
    assert!(fixture.source.is_dir());
    assert_eq!(fixture.count()?, 0);
    assert!(!fixture.library.join("OTHER/作品").exists());
    Ok(())
}

#[test]
fn move_reserves_source_paths_on_the_same_disk_and_can_cancel() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let key = start_move(&mut wizard, &fixture)?;
    let draft_key = shown(wizard.add_from(&fixture.db, file(fixture.source.join("起動.exe")))?);
    assert!(field(&mut wizard, &fixture, &draft_key, "start", "").is_err());
    assert_eq!(wdeck_storage::list(&fixture.db)?.len(), 1);

    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    wizard.cancel(&fixture.db, &key)?;
    for _ in 0..5 {
        if wizard.page(&key).is_none() {
            break;
        }
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("cancelled move published")
        })?;
    }
    assert!(fixture.source.join("起動.exe").is_file());
    assert!(!fixture.library.join("OTHER/作品").exists());
    assert!(wizard.page(&key).is_none());
    Ok(())
}

#[test]
fn dismissing_submitted_review_keeps_the_only_recovery_route() -> Result<()> {
    let fixture = Fixture::new()?;
    let key;
    {
        let mut wizard = fixture.open()?;
        key = start_copy(&mut wizard, &fixture)?;
        reach_confirm(&mut wizard, &fixture, &key)?;
        field(&mut wizard, &fixture, &key, "confirm", "")?;
        for _ in 0..10 {
            if event(&mut wizard, &fixture, |_, _, _| {
                anyhow::bail!("fixture index failure")
            })?
            .iter()
            .any(|message| matches!(message, Outcome::ImportFailed(_)))
            {
                break;
            }
        }
    }
    let target = fixture.library.join("OTHER/作品");
    let retained = fixture._temp.path().join("retained");
    fs::rename(&target, &retained)?;
    fs::create_dir_all(&target)?;
    fs::write(target.join("foreign.txt"), b"foreign contents")?;
    let mut wizard = fixture.open()?;
    event(&mut wizard, &fixture, register)?;
    assert!(!wizard.busy());
    assert!(wizard.cards().iter().any(|card| card.id == key));
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.cards().iter().any(|card| card.id == key));
    assert!(fixture.open()?.cards().iter().any(|card| card.id == key));
    assert!(retained.join("起動.exe").is_file());
    assert_eq!(fs::read(target.join("foreign.txt"))?, b"foreign contents");
    Ok(())
}

#[test]
fn metadata_worker_stays_busy_after_closing_its_page() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = Installation {
        native_id: None,
        origin: None,
        id: Uuid::new_v4(),
        name: "existing".into(),
        developer: String::new(),
        root: fixture.source.clone(),
        entry: fixture.source.join("起動.exe"),
        runner: Runner::Proton,
        art: Artwork::default(),
        vndb_work: None,
        vndb_release: None,
        category: "OTHER".into(),
        details: Default::default(),
        managed: None,
        position_version: 0,
    };
    let result = wizard.edit(&fixture.db, existing)?;
    let [Outcome::Show(key)] = result.as_slice() else {
        panic!("missing edit page");
    };
    field(&mut wizard, &fixture, key, "tab-next", "")?;
    field(&mut wizard, &fixture, key, "local-cover", "")?;
    wizard.select(
        &fixture.db,
        key,
        Pick::Cover,
        file(fixture.source.join("missing-local-image.png")),
    )?;
    assert!(wizard.busy());
    wizard.cancel(&fixture.db, key)?;
    assert!(wizard.busy());
    event(&mut wizard, &fixture, register)?;
    assert!(!wizard.busy());
    Ok(())
}

#[test]
fn verification_can_cancel_until_authorized_then_the_card_retires_after_registration() -> Result<()>
{
    use wdeck_protocol::ImportClose;
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    let cancel = wizard.close_policy(&key).unwrap();
    assert_eq!(cancel.action, ImportClose::CancelJob);
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    assert!(wizard.confirm_close(&fixture.db, &key, cancel)?.is_empty());
    while wizard.busy() {
        if let Some(policy) = wizard.close_policy(&key) {
            if policy.action == ImportClose::CloseView {
                assert!(wizard.confirm_close(&fixture.db, &key, policy)?.is_empty());
            } else {
                assert_eq!(policy.action, ImportClose::CancelJob);
            }
        }
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.close_policy(&key).is_none());
    assert!(!wizard.has_card(&key) && wizard.page(&key).is_none());
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

#[test]
fn closing_done_keeps_the_cleanup_record_until_the_worker_replies() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    for _ in 0..10 {
        if event(&mut wizard, &fixture, register)?
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Published(_)))
        {
            break;
        }
    }
    assert!(wizard.busy());
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.cards().iter().all(|card| card.id != key));
    assert!(wizard.page(&key).is_some());
    event(&mut wizard, &fixture, register)?;
    assert!(!wizard.busy());
    assert!(wizard.page(&key).is_none());
    assert_eq!(fixture.count()?, 1);
    assert!(fixture.library.join("OTHER/作品/起動.exe").is_file());
    Ok(())
}

#[test]
fn published_result_keeps_its_cleanup_when_the_task_snapshot_update_is_rejected() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    let outcomes = loop {
        let outcomes = event(&mut wizard, &fixture, |tx, installation, previous| {
            register(tx, installation, previous)?;
            tx.execute_batch(
                "CREATE TRIGGER reject_published_snapshot BEFORE UPDATE ON workflow_tasks BEGIN
                     SELECT RAISE(ABORT, 'synthetic published snapshot failure');
                 END;",
            )?;
            Ok(())
        })?;
        if outcomes
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Published(_)))
        {
            break outcomes;
        }
        assert!(wizard.busy());
    };
    assert!(outcomes.iter().any(|outcome| matches!(
        outcome,
        Outcome::Notify(toast) if toast.id == key && toast.body.contains("已添加到游戏库")
    )));
    assert!(wizard.busy());
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.page(&key).is_some());
    while wizard.busy() {
        event(&mut wizard, &fixture, |_, _, _| {
            panic!("cleanup registered a game")
        })?;
    }
    assert!(wizard.page(&key).is_none());
    assert_eq!(fixture.count()?, 1);
    assert!(fixture.library.join("OTHER/作品/起動.exe").is_file());
    assert!(fixture.source.join("起動.exe").is_file());
    Ok(())
}

#[test]
fn reopening_workflow_reconciles_visible_directory_after_registration_rollback() -> Result<()> {
    let fixture = Fixture::new()?;
    let key;
    {
        let mut wizard = fixture.open()?;
        key = start_copy(&mut wizard, &fixture)?;
        reach_confirm(&mut wizard, &fixture, &key)?;
        field(&mut wizard, &fixture, &key, "confirm", "")?;
        for _ in 0..10 {
            pending_tile(&wizard, &key);
            let outputs = event(&mut wizard, &fixture, |tx, installation, previous| {
                register(tx, installation, previous)?;
                anyhow::bail!("injected actor transaction failure");
            })?;
            if outputs
                .iter()
                .any(|output| matches!(output, Outcome::ImportFailed(_)))
            {
                break;
            }
        }
        assert!(fixture.library.join("OTHER/作品/起動.exe").is_file());
        assert_eq!(fixture.count()?, 0);
        let review = pending_tile(&wizard, &key);
        assert_eq!(review.kind, GameTaskKind::ImportPending);
        assert_eq!(review.detail, "等待文件核对");
        assert!(wizard
            .page(&key)
            .unwrap()
            .field("operation-check")
            .is_some());
    }
    let mut wizard = fixture.open()?;
    let outputs = loop {
        let recheck = pending_tile(&wizard, &key);
        assert_eq!(recheck.kind, GameTaskKind::Importing);
        assert_eq!(recheck.detail, "正在核对中断的文件操作");
        let outcomes = event(&mut wizard, &fixture, register)?;
        if !outcomes.is_empty() || !wizard.busy() {
            break outcomes;
        }
    };
    assert!(matches!(
        outputs.as_slice(),
        [Outcome::Published(_), Outcome::Notify(_)]
    ));
    assert_eq!(fixture.count()?, 1);
    assert!(wizard.import_tile(&key).is_none());
    assert!(!wizard.has_card(&key));
    Ok(())
}

#[test]
fn only_current_picker_can_replace_selection() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let draft_key = shown(wizard.add(&fixture.db)?);
    wizard.select(
        &fixture.db,
        &draft_key,
        Pick::Source,
        folder(fixture.source.clone()),
    )?;
    let page = wizard.page(&draft_key).unwrap();
    assert_eq!(
        page.fields
            .iter()
            .find(|field| field.key == "pick-source")
            .unwrap()
            .value,
        ""
    );
    let result = field(&mut wizard, &fixture, &draft_key, "pick-source", "")?;
    assert!(matches!(
        result.as_slice(),
        [Outcome::OpenPicker(Pick::Source, _)]
    ));
    wizard.select(
        &fixture.db,
        &draft_key,
        Pick::Source,
        folder(fixture.source.clone()),
    )?;
    wizard.select(
        &fixture.db,
        &draft_key,
        Pick::Source,
        folder(Path::new("/unapproved").into()),
    )?;
    let page = wizard.page(&draft_key).unwrap();
    assert_eq!(
        page.fields
            .iter()
            .find(|field| field.key == "pick-source")
            .unwrap()
            .value,
        "作品"
    );
    Ok(())
}

#[test]
fn changing_the_default_keeps_empty_and_selected_drafts_bound_across_restart() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut w = fixture.open()?;
    let blank = shown(w.add(&fixture.db)?);
    let selected = shown(w.add_from(&fixture.db, folder(fixture.source.clone()))?);
    let next = fixture._temp.path().join("next-library");
    w.set_root(next.clone())?;
    let fresh = shown(w.add(&fixture.db)?);
    for _ in 0..2 {
        for (key, root) in [
            (&blank, &fixture.library),
            (&selected, &fixture.library),
            (&fresh, &next),
        ] {
            let page = w.page(key).unwrap();
            assert_eq!(
                page.field("library-root").unwrap().value,
                root.to_string_lossy()
            );
        }
        drop(w);
        w = Workflow::open(&fixture.db, next.clone(), fixture.art.clone())?;
    }
    field(&mut w, &fixture, &blank, "pick-source", "")?;
    w.select(
        &fixture.db,
        &blank,
        Pick::Source,
        folder(fixture.source.clone()),
    )?;
    let original = publish_selected(&mut w, &fixture, &blank)?;
    assert!(original.managed_location());
    assert_eq!(original.root, fixture.library.join("OTHER/作品"));
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap and an actual synthetic PE and PNG"]
fn sandbox_reads_real_pe_and_caches_png_without_exposing_source_directory() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new()?;
    let pe = PathBuf::from(std::env::var_os("WD_WORKFLOW_TEST_PE").unwrap());
    let picture = PathBuf::from(std::env::var_os("WD_WORKFLOW_TEST_PNG").unwrap());
    let bubblewrap = PathBuf::from(std::env::var_os("WD_TEST_BWRAP").unwrap());
    fs::copy(pe, fixture.source.join("起動.exe"))?;
    let input = fixture.source.join("cover.png");
    fs::copy(picture, &input)?;
    fs::set_permissions(&input, fs::Permissions::from_mode(0o644))?;
    fs::set_permissions(&fixture.art, fs::Permissions::from_mode(0o700))?;
    let mut wizard = fixture.open()?;
    wizard.set_local_backend(Some(wdeck_workflow::LocalBackend {
        bubblewrap,
        worker: PathBuf::from(env!("CARGO_BIN_EXE_wdeck-workflow-metadata")),
    }));
    let key = start_copy(&mut wizard, &fixture)?;
    while wizard.page(&key).unwrap().field("entry-file-0").is_none() {
        event(&mut wizard, &fixture, register)?;
    }
    field(&mut wizard, &fixture, &key, "entry-file-0", "")?;
    let early = wizard.page(&key).unwrap();
    assert!(early.tabs && !early.accepts(early.revision, "art-next", ""));
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(
        wizard.page(&key).unwrap().error.is_empty(),
        "{:?}",
        wizard.page(&key)
    );
    field(&mut wizard, &fixture, &key, "tab-next", "")?;
    field(&mut wizard, &fixture, &key, "tab-next", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let gallery = wizard.page(&key).unwrap();
    let icon = gallery
        .fields
        .iter()
        .find(|f| f.key.starts_with("pe-icon-"))
        .unwrap();
    field(&mut wizard, &fixture, &key, &icon.key, "")?;
    event(&mut wizard, &fixture, register)?;
    for role in ["as-cover", "as-hero", "as-logo", "as-icon"] {
        assert!(wizard.page(&key).unwrap().field(role).is_some());
    }
    field(&mut wizard, &fixture, &key, "back", "")?;
    field(&mut wizard, &fixture, &key, "local-cover", "")?;
    wizard.select(&fixture.db, &key, Pick::Cover, file(input))?;
    event(&mut wizard, &fixture, register)?;
    assert!(
        wizard.page(&key).unwrap().error.is_empty(),
        "{:?}",
        wizard.page(&key)
    );
    assert!(wizard
        .page(&key)
        .unwrap()
        .fields
        .iter()
        .any(|field| field.key == "as-icon"));
    let selected = wizard.page(&key).unwrap().art;
    assert!(Path::new(&selected).starts_with("/dev/shm") && Path::new(&selected).is_file());
    field(&mut wizard, &fixture, &key, "as-icon", "")?;
    assert!(wizard
        .page(&key)
        .unwrap()
        .fields
        .iter()
        .any(|field| field.key == "local-picture-0" && field.primary));
    assert_eq!(fs::read_dir(&fixture.art)?.count(), 0);
    let persisted: String = fixture.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key=?",
        [&key],
        |row| row.get(0),
    )?;
    assert!(!persisted.contains("/dev/shm"));
    drop(wizard);
    assert!(!Path::new(&selected).exists());
    let restored = fixture.open()?;
    assert!(restored.page(&key).unwrap().art.is_empty());
    assert_eq!(fs::read_dir(&fixture.art)?.count(), 0);
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap and the actual synthetic PE with multiple icon sizes"]
fn installed_editor_reads_pe_and_applies_multiple_sizes_without_reimporting() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new()?;
    fs::set_permissions(&fixture.art, fs::Permissions::from_mode(0o700))?;
    let pe = PathBuf::from(std::env::var_os("WD_WORKFLOW_TEST_PE").unwrap());
    let entry = fixture.source.join("起動.exe");
    fs::copy(&pe, &entry)?;
    let existing = fixture.installation()?;
    let tx = fixture.db.unchecked_transaction()?;
    register(&tx, &existing, None)?;
    tx.commit()?;
    let mut wizard = fixture.open()?;
    wizard.set_local_backend(Some(wdeck_workflow::LocalBackend {
        bubblewrap: PathBuf::from(std::env::var_os("WD_TEST_BWRAP").unwrap()),
        worker: PathBuf::from(env!("CARGO_BIN_EXE_wdeck-workflow-metadata")),
    }));
    let key = start_edit(&mut wizard, &fixture, existing.clone())?;
    assert!(wizard.busy());
    event(&mut wizard, &fixture, register)?;
    let metadata = wizard.page(&key).unwrap();
    assert!(metadata.error.is_empty(), "{}", metadata.error);
    for (key_name, expected, action) in [
        ("pick-name", "wDeck Media Test", "back"),
        ("pick-maker", "Fixture Studio", "value-0"),
    ] {
        field(&mut wizard, &fixture, &key, key_name, "")?;
        assert!(wizard
            .page(&key)
            .unwrap()
            .fields
            .iter()
            .any(|f| f.key == "value-0" && f.label == expected));
        field(&mut wizard, &fixture, &key, action, "")?;
    }
    field(&mut wizard, &fixture, &key, "tab-next", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let artwork = wizard.page(&key).unwrap();
    let frame_key = |size: &str| {
        artwork
            .fields
            .iter()
            .find(|f| f.key.starts_with("pe-icon-") && f.value.contains(size))
            .unwrap()
            .key
            .clone()
    };
    assert!(artwork.field("inspect-pe").is_none());
    let small = frame_key("16 × 16");
    let large = frame_key("64 × 64");
    for key in [&small, &frame_key("32 × 32"), &large] {
        assert!(matches!(&artwork.field(key).unwrap().control,
            wdeck_protocol::Control::Image(path) if Path::new(path).is_file()));
    }
    field(&mut wizard, &fixture, &key, &small, "")?;
    event(&mut wizard, &fixture, register)?;
    let small_artwork = wizard.page(&key).unwrap();
    assert!(small_artwork.error.is_empty(), "{}", small_artwork.error);
    let small_preview = small_artwork.art;
    field(&mut wizard, &fixture, &key, "back", "")?;
    field(&mut wizard, &fixture, &key, &large, "")?;
    event(&mut wizard, &fixture, register)?;
    let artwork = wizard.page(&key).unwrap();
    assert!(artwork.error.is_empty(), "{}", artwork.error);
    assert_eq!(artwork.field("as-icon").unwrap().label, "选为启动图标");
    let selected = artwork.art;
    assert!(Path::new(&selected).is_file());
    assert!(Path::new(&small_preview).is_file());
    assert_ne!(selected, small_preview);
    field(&mut wizard, &fixture, &key, "as-icon", "")?;

    let replaced = fixture.source.join("new-entry.exe");
    fs::copy(&pe, &replaced)?;
    fs::rename(&replaced, &entry)?;
    field(&mut wizard, &fixture, &key, &small, "")?;
    event(&mut wizard, &fixture, register)?;
    let artwork = wizard.page(&key).unwrap();
    assert!(artwork.error.contains("无法读取"));
    assert!(artwork.fields.iter().any(|f| f.primary
        && matches!(&f.control,wdeck_protocol::Control::Image(path) if path==&selected)));
    assert_eq!(fs::read_dir(&fixture.art)?.count(), 0);
    field(&mut wizard, &fixture, &key, "art-next", "")?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    let outcomes = event(&mut wizard, &fixture, register)?;
    let [Outcome::Published(result)] = outcomes.as_slice() else {
        panic!("expected metadata update");
    };
    assert_eq!(
        Path::new(&result.art.icon).file_name(),
        Path::new(&selected).file_name()
    );
    assert_eq!(
        Path::new(&result.art.icon).parent(),
        Some(fixture.art.as_path())
    );
    assert!(Path::new(&result.art.icon).is_file());
    assert_eq!(fs::read_dir(&fixture.art)?.count(), 2);
    assert!(!Path::new(&selected).exists() && !Path::new(&small_preview).exists());
    assert_eq!(result.developer, "Fixture Studio");
    assert_eq!(result.id, existing.id);
    assert_eq!(result.root, existing.root);
    assert_eq!(result.entry, existing.entry);
    assert_eq!(result.origin, existing.origin);
    assert_eq!(fixture.count()?, 1);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

fn remote_fixture(w: &mut Workflow) -> wdeck_protocol::RemoteSource {
    use wdeck_protocol::*;
    let info = ConnectionInfo {
        key: "test".into(),
        revision: 1,
        endpoint: Endpoint {
            host: "fixture".into(),
            user: "fixture".into(),
            port: 445,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut location = info.root();
    location.parts = vec!["Library".into(), "new.exe".into()];
    w.set_connections(Default::default(), vec![info]);
    RemoteSource {
        location,
        directory: false,
    }
}
#[test]
fn remote_draft_opens_independently_and_cannot_register_or_move() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut w = fixture.open()?;
    let source = remote_fixture(&mut w);
    let mut root = source.clone();
    root.location.parts.pop();
    root.directory = true;
    assert!(w
        .network_source(&fixture.db, None, root.clone(), None)
        .is_err());
    root.location.parts.clear();
    assert!(w.network_source(&fixture.db, None, root, None).is_err());
    let draft_key = shown(w.add_from(&fixture.db, folder(fixture.source.clone()))?);
    let first = shown(w.network_source(&fixture.db, None, source.clone(), None)?);
    let second = shown(w.network_source(&fixture.db, None, source, None)?);
    assert_ne!(first, second);
    assert_eq!(draft_mode(&w, &draft_key), 1);
    assert_eq!(w.cards().len(), 3);
    let draft_key = second;
    let page = w.page(&draft_key).unwrap();
    for value in ["0", "1", "2", "3"] {
        assert!(!page.accepts(page.revision, "mode", value));
    }
    assert!(page.field("plan-check").is_none());
    assert_eq!(
        fixture
            .db
            .query_row("SELECT connection_id FROM network_transfers", [], |r| {
                r.get::<_, String>(0)
            })?,
        "test"
    );
    field(&mut w, &fixture, &draft_key, "pick-source", "")?;
    w.select(
        &fixture.db,
        &draft_key,
        Pick::Source,
        folder(fixture.source.clone()),
    )?;
    assert_eq!(draft_mode(&w, &draft_key), 1);
    Ok(())
}
#[test]
fn remote_exe_scope_keeps_only_a_valid_relative_hint_for_the_selected_draft() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut w = fixture.open()?;
    let mut source = remote_fixture(&mut w);
    let key = shown(w.add(&fixture.db)?);
    field(&mut w, &fixture, &key, "pick-source", "")?;
    let revision = w.network_source_revision(&key).unwrap();
    for (directory, hint) in [
        (false, "Run.exe"),
        (true, "/outside/Run.exe"),
        (true, "../Run.exe"),
        (true, "bin/File.nup"),
        (true, "a/b/c/d/Run.exe"),
    ] {
        source.directory = directory;
        assert!(w
            .network_source_with_hint(
                &fixture.db,
                Some(&key),
                source.clone(),
                None,
                Some(hint.into())
            )
            .is_err());
        assert_eq!(w.network_source_revision(&key), Some(revision));
    }
    source.location.parts[1] = "Game".into();
    let accepted = w.network_source_with_hint(
        &fixture.db,
        Some(&key),
        source.clone(),
        None,
        Some("a/b/c/Run.EXE".into()),
    )?;
    assert_eq!(shown(accepted), key);
    assert!(w
        .network_source_with_hint(
            &fixture.db,
            Some(&key),
            source,
            None,
            Some("different.exe".into())
        )
        .is_err());
    drop(w);
    let w = fixture.open()?;
    assert!(w.is_draft(&key) && !w.busy());
    let saved: String = fixture.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key=?1",
        [&key],
        |row| row.get(0),
    )?;
    let data: serde_json::Value = serde_json::from_str(&saved)?;
    assert_eq!(data["entry"], "a/b/c/Run.EXE");
    assert_eq!(data["mode"], "copy");
    assert_eq!(data["source"], "Library/Game");
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn pending_transfer_cold_start_is_offline_and_stale_endpoint_cannot_resume() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut w = fixture.open()?;
    let source = remote_fixture(&mut w);
    let draft_key = shown(w.network_source(&fixture.db, None, source, None)?);
    let out = field(&mut w, &fixture, &draft_key, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected import")
    };
    event(&mut w, &fixture, register)?;
    // Simulate process exit without committing an in-flight worker reply.
    // The old process would also have released its download lock on exit.
    let pending = w.events().clone();
    drop(w);
    loop {
        match pending.recv_timeout(Duration::from_secs(5)) {
            Ok(_) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            Err(err) => return Err(err.into()),
        }
    }
    let mut w = fixture.open()?;
    assert!(!w.busy());
    assert!(w.page(key).unwrap().field("retry").is_some());
    field(&mut w, &fixture, key, "retry", "")?;
    while w.busy() {
        event(&mut w, &fixture, register)?;
    }
    assert!(w.page(key).unwrap().error.contains("更改"));
    w.cancel(&fixture.db, key)?;
    while w.busy() {
        event(&mut w, &fixture, register)?;
    }
    assert_eq!(fixture.count()?, 0);
    Ok(())
}
