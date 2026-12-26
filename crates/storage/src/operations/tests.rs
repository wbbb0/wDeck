use super::*;
use crate::{
    fs::Dir, issue, prepare, prepare_move, record_prepared, replacement_candidate,
    verify_for_publish, verify_move_for_publish, verify_replacement, Cancellation, ImportMode,
    JobState, Result, WorkOptions,
};
use rusqlite::{params, Connection, Transaction};
use std::cell::Cell;
use std::fs;
use std::path::Path;
use std::process::Command;

thread_local! { static CHECKPOINT: Cell<usize> = const { Cell::new(0) }; }

pub(super) fn checkpoint() -> Result<()> {
    CHECKPOINT.with(|step| {
        let next = step.get() + 1;
        step.set(next);
        let stop = std::env::var("WD_OP_TEST_CHECKPOINT")
            .ok()
            .and_then(|step| step.parse().ok());
        if stop == Some(next) {
            if std::env::var_os("WD_OP_TEST_NO_SPACE").is_some() {
                return Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into());
            }
            unsafe { libc::_exit(73) };
        }
        Ok(())
    })
}

fn database(home: &Path) -> Result<Connection> {
    let db = Connection::open(home.join("operations.db"))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
    crate::install_schema(&db)?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS registration (id TEXT PRIMARY KEY)",
        [],
    )?;
    Ok(db)
}

fn register(db: &Transaction<'_>, published: &Published) -> Result<()> {
    db.execute(
        "INSERT INTO registration VALUES (?1)",
        [published.job_id.to_string()],
    )?;
    Ok(())
}

fn roots(home: &Path) -> Result<MoveRoots> {
    MoveRoots::new(vec![home.join("Downloads"), home.join("Games")])
}

fn setup(home: &Path, operation: &str) -> Result<Job> {
    let source = home.join("Downloads/game");
    let library = home.join("Games");
    fs::create_dir_all(&source)?;
    fs::create_dir(&library)?;
    fs::write(source.join("new.exe"), b"new data")?;
    let plan = ImportPlan {
        source,
        library_root: Some(library.clone()),
        destination: Some("Installed".into()),
        mode: if operation == "move" {
            ImportMode::Move
        } else {
            ImportMode::Copy
        },
    };
    let db = database(home)?;
    let roots = roots(home)?;
    let cancel = Cancellation::default();
    let job = crate::create_prepared_idempotent(
        &db,
        Uuid::new_v4(),
        crate::prepare_job_creation(plan, Some(&roots))?,
    )?;
    let prepared = if operation == "move" {
        prepare_move(&job, &WorkOptions::default(), &cancel, &[], &roots)?
    } else {
        prepare(&job, &WorkOptions::default(), &cancel)?
    };
    let mut job = record_prepared(&db, job.id, &prepared)?;
    if operation == "replace" {
        fs::create_dir(library.join("Installed"))?;
        fs::write(library.join("Installed/old.exe"), b"old data")?;
    } else if operation == "volumes" {
        crate::publish(&db, job.id, register)?;
        job = crate::load(&db, job.id)?.unwrap();
        let volume_names = vec!["Fixture.part1.rar".into(), "Fixture.part2.rar".into()];
        let download = home.join("Downloads");
        for (index, name) in volume_names.iter().enumerate() {
            fs::write(download.join(name), format!("volume {index}"))?;
        }
        job.plan.source = download.join(&volume_names[0]);
        job.plan.mode = ImportMode::ExtractRar;
        let prepared = job.prepared.as_mut().unwrap();
        prepared.archive = Some(crate::rar::synthetic_archive(
            &Dir::open(&download)?,
            &volume_names,
        )?);
        prepared.source =
            crate::tree::Binding::of(&Dir::open(&download)?.read_path(&volume_names[0])?)?;
        db.execute(
            "UPDATE storage_jobs SET plan = ?1, prepared = ?2 WHERE id = ?3",
            params![
                serde_json::to_string(&job.plan)?,
                serde_json::to_string(prepared)?,
                job.id.to_string()
            ],
        )?;
    }
    Ok(job)
}

fn start(db: &Connection, home: &Path, job: &Job, operation: &str) -> Result<AuthorizedOperation> {
    let cancel = Cancellation::default();
    let roots = roots(home)?;
    let prepared = match operation {
        "volumes" => prepare_retirement(job, &cancel, &[], &roots)?,
        "replace" => {
            let approval = replacement_candidate(job, &cancel, &[], &roots)?;
            let verified = verify_replacement(job, &cancel, &[], &roots, &approval)?;
            prepare_publication(job, verified, &cancel)?
        }
        "move" => prepare_publication(
            job,
            verify_move_for_publish(job, &cancel, &[], &roots)?,
            &cancel,
        )?,
        _ => prepare_publication(job, verify_for_publish(job, &cancel)?, &cancel)?,
    };
    begin_operation(db, prepared)
}

#[test]
fn a_live_copy_publish_skips_rereading_only_the_unchanged_verified_payload() -> Result<()> {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    for changed in [false, true] {
        let home = tempfile::tempdir()?;
        if !Dir::open(home.path())?.supports_live_stamps() {
            return Ok(());
        }
        let job = setup(home.path(), "copy")?;
        let db = database(home.path())?;
        let verified = Arc::new(AtomicUsize::new(0));
        let recorded = verified.clone();
        let progress: crate::ProgressSink = Arc::new(move |value| {
            if value.phase == crate::WorkPhase::Verify {
                recorded.fetch_add(1, Ordering::Relaxed);
            }
        });
        let authorized = start(&db, home.path(), &job, "copy")?;
        let staged = home
            .path()
            .join("Games/.wdeck-staging")
            .join(job.id.to_string());
        let callbacks = Cell::new(0);
        let report = execute_operation_with_progress(
            authorized,
            || {
                callbacks.set(callbacks.get() + 1);
                if changed && callbacks.get() == 3 {
                    // Edit bytes without changing the directory stamp or file size.
                    fs::write(staged.join("payload/new.exe"), b"bad data")?;
                }
                Ok(())
            },
            Some(progress.clone()),
        );
        assert_eq!(callbacks.get(), 4);
        if changed {
            assert_eq!(report.outcome, OperationOutcome::Review);
            assert_eq!(report.issue(), Some(Issue::SourceChanged));
            assert!(verified.load(Ordering::Relaxed) > 0);
        } else {
            assert!(matches!(report.outcome, OperationOutcome::Published(_)));
            assert_eq!(verified.load(Ordering::Relaxed), 0);
            let cancel = Cancellation::default().with_progress(Some(progress));
            let recovery = inspect_operation(report.intent(), &cancel, &[]);
            assert_eq!(report.outcome, recovery.outcome);
            assert!(verified.load(Ordering::Relaxed) > 0);
        }
    }
    Ok(())
}

#[test]
fn child_process() -> Result<()> {
    let Some(home) = std::env::var_os("WD_OP_TEST_HOME") else {
        return Ok(());
    };
    let home = PathBuf::from(home);
    let operation = std::env::var("WD_OP_TEST_KIND")?;
    let db = database(&home)?;
    let result = if operation == "restore" {
        let intent = pending_operations(&db)?.pop().unwrap();
        let prepared = prepare_restore(&intent, &Cancellation::default(), &[], &roots(&home)?)?;
        execute_restore(begin_restore(&db, prepared)?, || Ok(()))
    } else {
        let job = crate::list(&db)?.pop().unwrap();
        execute_operation(start(&db, &home, &job, &operation)?, || Ok(()))
    };
    if std::env::var_os("WD_OP_TEST_NO_SPACE").is_some() {
        assert_eq!(result.issue(), Some(Issue::NoSpace));
        assert_eq!(
            finish_operation(&db, &result, register)?,
            OperationOutcome::Review
        );
        return Ok(());
    }
    if std::env::var("WD_OP_TEST_CHECKPOINT")? == "0" {
        finish_operation(&db, &result, register)?;
        unsafe { libc::_exit(73) };
    }
    anyhow::bail!("checkpoint was not reached, issue: {:?}", result.issue())
}

fn run_child(home: &Path, operation: &str, stop: usize, no_space: bool) -> Result<()> {
    let mut executable = Command::new(std::env::current_exe()?);
    executable
        .args(["--exact", "operations::tests::child_process", "--nocapture"])
        .env("WD_OP_TEST_HOME", home)
        .env("WD_OP_TEST_KIND", operation)
        .env("WD_OP_TEST_CHECKPOINT", stop.to_string())
        .env("HOME", home);
    if no_space {
        executable.env("WD_OP_TEST_NO_SPACE", "1");
    }
    let output = executable.output()?;
    assert_eq!(
        output.status.code(),
        Some(if no_space { 0 } else { 73 }),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn restart(home: &Path) -> Result<(Connection, OperationReport)> {
    let db = database(home)?;
    let intent = pending_operations(&db)?.pop().unwrap();
    let first = inspect_operation(&intent, &Cancellation::default(), &[]);
    let second = inspect_operation(&intent, &Cancellation::default(), &[]);
    assert_eq!(first.outcome, second.outcome);
    assert_eq!(first.locations(), second.locations());
    Ok((db, first))
}

fn count(db: &Connection) -> Result<usize> {
    let count: i64 = db.query_row("SELECT count(*) FROM registration", [], |row| row.get(0))?;
    Ok(usize::try_from(count)?)
}

fn prepare_reference(db: &Connection, path: PathBuf) -> Result<Job> {
    let job = crate::create(
        db,
        &ImportPlan {
            source: path,
            library_root: None,
            destination: None,
            mode: ImportMode::Reference,
        },
    )?;
    let prepared = prepare(&job, &WorkOptions::default(), &Cancellation::default())?;
    record_prepared(db, job.id, &prepared)
}

#[test]
fn reference_interruption_and_changed_nested_entry_require_a_fresh_index() -> Result<()> {
    for finish_live in [false, true] {
        let home = tempfile::tempdir()?;
        let db = database(home.path())?;
        let source = home.path().join("source");
        fs::create_dir_all(source.join("sub"))?;
        let entry = source.join("sub/a.exe");
        fs::write(&entry, b"old exe")?;
        let job = prepare_reference(&db, source)?;
        let authorized = start(&db, home.path(), &job, "reference")?;
        fs::write(&entry, b"new exe")?;
        let report = if finish_live {
            let report = execute_operation(authorized, || Ok(()));
            assert_eq!(report.issue(), Some(Issue::SourceChanged));
            report
        } else {
            drop(authorized);
            let (_, report) = restart(home.path())?;
            report
        };
        assert_eq!(
            finish_operation(&db, &report, register)?,
            OperationOutcome::Unchanged
        );
        assert_eq!(crate::load(&db, job.id)?.unwrap().state, JobState::Ready);
        assert!(pending_operations(&db)?.is_empty());
        assert_eq!(count(&db)?, 0);
        assert_eq!(fs::read(entry)?, b"new exe");
    }
    Ok(())
}

#[test]
#[ignore = "requires a private mount namespace with bind mount support"]
fn reference_accepts_explicit_local_directory_mount() -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    struct Mount(CString);
    impl Drop for Mount {
        fn drop(&mut self) {
            unsafe {
                libc::umount2(self.0.as_ptr(), libc::MNT_DETACH);
            }
        }
    }

    let home = tempfile::tempdir()?;
    let db = database(home.path())?;
    let payload = home.path().join("data");
    let mount = home.path().join("selected");
    fs::create_dir(&payload)?;
    fs::create_dir(&mount)?;
    fs::write(payload.join("a.exe"), b"reference")?;
    let payload_c = CString::new(payload.as_os_str().as_bytes())?;
    let mount_c = CString::new(mount.as_os_str().as_bytes())?;
    if unsafe {
        libc::mount(
            payload_c.as_ptr(),
            mount_c.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    let _mount = Mount(mount_c);
    let job = prepare_reference(&db, mount.clone())?;
    let operation = start(&db, home.path(), &job, "reference")?;
    let report = execute_operation(operation, || Ok(()));
    let OperationOutcome::Published(published) = finish_operation(&db, &report, register)? else {
        anyhow::bail!(
            "explicit local mount failed reference verification: {:?}",
            report.issue()
        );
    };
    assert_eq!(published.path, mount);
    assert_eq!(fs::read(payload.join("a.exe"))?, b"reference");
    Ok(())
}

#[test]
#[ignore = "requires an isolated Linux PID namespace for occupancy checks"]
fn recycle_targets_and_info_are_protected_before_authorization() -> Result<()> {
    for operation in ["volumes", "replace"] {
        let home = tempfile::tempdir()?;
        let job = setup(home.path(), operation)?;
        let db = database(home.path())?;
        let roots = roots(home.path())?;
        let cancel = Cancellation::default();
        let trash = home.path().join(".local/share/Trash");
        let prepare = |protected: &[PathBuf]| {
            if operation == "volumes" {
                prepare_retirement(&job, &cancel, protected, &roots)
            } else {
                let candidate = replacement_candidate(&job, &cancel, protected, &roots)?;
                let verified = verify_replacement(&job, &cancel, protected, &roots, &candidate)?;
                prepare_publication_protected(&job, verified, &cancel, protected)
            }
        };
        fs::create_dir_all(&trash)?;
        for protected in [trash.clone(), trash.join("files"), trash.join("info")] {
            assert_eq!(
                issue(&prepare(&[protected]).err().unwrap()),
                Issue::Conflict
            );
            assert_eq!(fs::read_dir(&trash)?.count(), 0);
        }
        let intent = prepare(&[])?.intent().clone();
        for path in [trash.join("files"), trash.join("info")] {
            let report = intent.check_path_reservations(std::slice::from_ref(&path));
            assert_eq!(issue(&report.unwrap_err()), Issue::Conflict);
            assert_eq!(
                issue(&prepare(std::slice::from_ref(&path)).err().unwrap()),
                Issue::Conflict
            );
            assert_eq!(fs::read_dir(path)?.count(), 0);
        }
        let sibling = trash.join("files/unrelated");
        let sibling_info = trash.join("info/unrelated.trashinfo");
        fs::write(&sibling, b"protected sibling")?;
        fs::write(&sibling_info, b"protected sibling metadata")?;
        prepare(&[sibling.clone(), sibling_info.clone()])?;
        assert_eq!(fs::read(sibling)?, b"protected sibling");
        assert_eq!(fs::read(sibling_info)?, b"protected sibling metadata");
        assert!(pending_operations(&db)?.is_empty());
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated Linux PID namespace for occupancy checks"]
fn restore_rejects_content_changes_between_inspection_and_rename() -> Result<()> {
    for operation in ["replace", "volumes"] {
        let home = tempfile::tempdir()?;
        setup(home.path(), operation)?;
        if operation == "replace" {
            let original = home.path().join("Games/Installed");
            fs::create_dir(original.join("sub"))?;
            fs::write(original.join("sub/other.exe"), b"old data")?;
        }
        run_child(home.path(), operation, 4, false)?;
        let (db, report) = restart(home.path())?;
        let item = &report.intent().retirements[0];
        let payload = if operation == "replace" {
            item.to.path.join("sub/other.exe")
        } else {
            item.to.path.clone()
        };
        let info = &item.info.location.path;
        let record = fs::read(info)?;
        let prepared = prepare_restore(
            report.intent(),
            &Cancellation::default(),
            &[],
            &roots(home.path())?,
        )?;
        let authorized = begin_restore(&db, prepared)?;
        let updated = Cell::new(false);
        let modified = fs::metadata(&payload)?.modified()?;
        let restored = execute_restore(authorized, || {
            if !updated.replace(true) {
                fs::write(&payload, b"new data")?;
                fs::File::options()
                    .write(true)
                    .open(&payload)?
                    .set_times(fs::FileTimes::new().set_modified(modified))?;
            }
            Ok(())
        });
        assert!(updated.get());
        assert_eq!(restored.issue(), Some(Issue::SourceChanged));
        assert_eq!(
            finish_operation(&db, &restored, register)?,
            OperationOutcome::Review
        );
        assert!(!item.from.path.exists());
        assert_eq!(fs::read(payload)?, b"new data");
        assert_eq!(fs::read(info)?, record);
        assert_eq!(pending_operations(&db)?.len(), 1);
    }
    Ok(())
}

#[test]
fn publication_interruptions_and_registration() -> Result<()> {
    for checkpoint in [1, 2, 0] {
        let home = tempfile::tempdir()?;
        setup(home.path(), "copy")?;
        run_child(home.path(), "copy", checkpoint, false)?;
        let db = database(home.path())?;
        if checkpoint == 0 {
            assert!(pending_operations(&db)?.is_empty());
        } else {
            let (_, report) = restart(home.path())?;
            assert_eq!(count(&db)?, 0);
            let outcome = finish_operation(&db, &report, register)?;
            assert_eq!(
                matches!(outcome, OperationOutcome::Published(_)),
                checkpoint == 2
            );
            assert_eq!(
                matches!(outcome, OperationOutcome::Unchanged),
                checkpoint == 1
            );
        }
        assert_eq!(count(&db)?, usize::from(checkpoint != 1));
        assert_eq!(
            fs::read(home.path().join("Downloads/game/new.exe"))?,
            b"new data"
        );
        assert_eq!(
            home.path().join("Games/Installed/new.exe").is_file(),
            checkpoint != 1
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated Linux PID namespace for occupancy checks"]
fn recovery_verifies_contents_after_the_last_parent_sync() -> Result<()> {
    for (operation, sync_count) in [("copy", 2), ("volumes", 3), ("restore", 4)] {
        let home = tempfile::tempdir()?;
        let payload = match operation {
            "copy" => {
                setup(home.path(), "copy")?;
                run_child(home.path(), "copy", 2, false)?;
                home.path().join("Games/Installed/new.exe")
            }
            "volumes" => {
                setup(home.path(), "volumes")?;
                run_child(home.path(), "volumes", 8, false)?;
                home.path().join("Games/Installed/new.exe")
            }
            "restore" => {
                setup(home.path(), "replace")?;
                run_child(home.path(), "replace", 4, false)?;
                run_child(home.path(), "restore", 4, false)?;
                home.path().join("Games/Installed/old.exe")
            }
            _ => unreachable!(),
        };
        let db = database(home.path())?;
        let intent = pending_operations(&db)?.pop().unwrap();
        let snapshot = crate::fs::Stamp::of(&fs::metadata(payload.parent().unwrap())?);
        let mut synced = 0;
        let report =
            worker::inspect_operation_with_sync(&intent, &Cancellation::default(), &[], |dir| {
                dir.sync()?;
                synced += 1;
                if synced == sync_count {
                    fs::write(&payload, b"bad data")?;
                }
                Ok(())
            });
        assert_eq!(synced, sync_count);
        assert_eq!(
            crate::fs::Stamp::of(&fs::metadata(payload.parent().unwrap())?),
            snapshot
        );
        assert_eq!(report.issue(), Some(Issue::SourceChanged));
        assert_eq!(
            finish_operation(&db, &report, |_, _| panic!("registered changed payload"))?,
            OperationOutcome::Review
        );
        assert_eq!(pending_operations(&db)?, [intent]);
        assert_eq!(fs::read(payload)?, b"bad data");
    }
    Ok(())
}

#[test]
fn recovery_parent_sync_failure_keeps_the_intent_for_retry() -> Result<()> {
    let home = tempfile::tempdir()?;
    setup(home.path(), "copy")?;
    run_child(home.path(), "copy", 2, false)?;
    let db = database(home.path())?;
    let intent = pending_operations(&db)?.pop().unwrap();
    let protected = home.path().join("Games/Installed");
    let report = worker::inspect_operation_with_sync(
        &intent,
        &Cancellation::default(),
        &[protected],
        |_| panic!("synced overlapping protected scope"),
    );
    assert_eq!(report.issue(), Some(Issue::Conflict));
    assert_eq!(report.outcome, OperationOutcome::Review);
    let report =
        worker::inspect_operation_with_sync(&intent, &Cancellation::default(), &[], |_| {
            Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
        });
    assert_eq!(report.issue(), Some(Issue::NoSpace));
    assert_eq!(
        finish_operation(&db, &report, |_, _| panic!("registered after sync failure"))?,
        OperationOutcome::Review
    );
    assert_eq!(
        pending_operations(&db)?.as_slice(),
        std::slice::from_ref(&intent)
    );
    let report = inspect_operation(&intent, &Cancellation::default(), &[]);
    assert!(matches!(
        finish_operation(&db, &report, register)?,
        OperationOutcome::Published(_)
    ));
    assert!(pending_operations(&db)?.is_empty());
    Ok(())
}

#[test]
fn database_full_before_intent_or_during_registration() -> Result<()> {
    let home = tempfile::tempdir()?;
    let job = setup(home.path(), "copy")?;
    let db = database(home.path())?;
    db.execute_batch("CREATE TABLE fill (content BLOB); CREATE TRIGGER fill_intent BEFORE INSERT ON storage_operation_intents BEGIN INSERT INTO fill VALUES (zeroblob(1048576)); END;")?;
    let pages: i64 = db.pragma_query_value(None, "page_count", |row| row.get(0))?;
    db.pragma_update(None, "max_page_count", pages)?;
    let error = start(&db, home.path(), &job, "copy").err().unwrap();
    assert_eq!(issue(&error), Issue::NoSpace);
    assert_eq!(crate::load(&db, job.id)?.unwrap().state, JobState::Ready);
    assert!(pending_operations(&db)?.is_empty());
    assert!(!home.path().join("Games/Installed").exists());
    db.execute("DROP TRIGGER fill_intent", [])?;
    db.pragma_update(None, "max_page_count", pages + 10)?;
    let report = execute_operation(start(&db, home.path(), &job, "copy")?, || Ok(()));
    assert!(matches!(report.outcome, OperationOutcome::Published(_)));
    let error = finish_operation(&db, &report, |tx, published| {
        register(tx, published)?;
        tx.execute("INSERT INTO fill VALUES (zeroblob(1048576))", [])?;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(issue(&error), Issue::NoSpace);
    assert_eq!(count(&db)?, 0);
    assert_eq!(pending_operations(&db)?.len(), 1);
    let (_, report) = restart(home.path())?;
    assert!(matches!(
        finish_operation(&db, &report, register)?,
        OperationOutcome::Published(_)
    ));
    assert_eq!(count(&db)?, 1);
    Ok(())
}

#[test]
fn occupied_name_and_orphaned_intent_preserve_both_sides() -> Result<()> {
    let home = tempfile::tempdir()?;
    let job = setup(home.path(), "copy")?;
    let db = database(home.path())?;
    let operation = start(&db, home.path(), &job, "copy")?;
    let target = home.path().join("Games/Installed");
    fs::create_dir(&target)?;
    fs::write(target.join("external"), b"preserve me")?;
    let report = execute_operation(operation, || Ok(()));
    assert_eq!(report.issue(), Some(Issue::Conflict));
    assert_eq!(
        finish_operation(&db, &report, register)?,
        OperationOutcome::Review
    );
    db.execute(
        "DELETE FROM storage_jobs WHERE id = ?1",
        [job.id.to_string()],
    )?;
    let (_, report) = restart(home.path())?;
    assert_eq!(report.intent().job_id(), job.id);
    assert_eq!(
        finish_operation(&db, &report, register)?,
        OperationOutcome::Review
    );
    assert_eq!(fs::read(target.join("external"))?, b"preserve me");
    assert!(report.intent().paths().contains(&target));
    Ok(())
}

#[test]
fn recovery_excludes_its_private_stage_but_requires_the_original_parent() -> Result<()> {
    let home = tempfile::tempdir()?;
    let job = setup(home.path(), "copy")?;
    let db = database(home.path())?;
    let execution = start(&db, home.path(), &job, "copy")?;
    let stage = home.path().join("Games/.wdeck-staging");
    let result = execute_operation(execution, || Ok(()));
    assert!(matches!(result.outcome, OperationOutcome::Published(_)));
    assert!(crate::recover(&db, job.id, |_, _| panic!(
        "legacy recovery registered a pending operation"
    ))
    .is_err());
    let report = inspect_operation(result.intent(), &Cancellation::default(), &[stage]);
    assert!(matches!(report.outcome, OperationOutcome::Published(_)));
    let library = home.path().join("Games");
    let original = home.path().join("OldGames");
    fs::rename(&library, &original)?;
    fs::create_dir_all(library.join("Installed"))?;
    fs::write(library.join("Installed/other.exe"), b"external data")?;
    let (_, report) = restart(home.path())?;
    assert_eq!(
        finish_operation(&db, &report, register)?,
        OperationOutcome::Review
    );
    assert_eq!(fs::read(original.join("Installed/new.exe"))?, b"new data");
    assert_eq!(
        fs::read(library.join("Installed/other.exe"))?,
        b"external data"
    );
    Ok(())
}

#[test]
#[ignore = "requires an isolated Linux PID namespace for occupancy checks"]
fn replacement_and_move_interruptions() -> Result<()> {
    for (operation, checkpoints) in [("move", 2), ("replace", 6)] {
        for stop in 1..=checkpoints {
            let home = tempfile::tempdir()?;
            setup(home.path(), operation)?;
            run_child(home.path(), operation, stop, false)?;
            let (db, report) = restart(home.path())?;
            let outcome = finish_operation(&db, &report, register)?;
            let expected = if stop == 1 {
                "unchanged"
            } else if stop == checkpoints {
                "published"
            } else {
                "review"
            };
            assert!(match outcome {
                OperationOutcome::Unchanged => expected == "unchanged",
                OperationOutcome::Published(_) => expected == "published",
                OperationOutcome::Review => expected == "review",
                _ => false,
            });
            assert_eq!(count(&db)?, usize::from(stop == checkpoints));
            if operation == "replace" {
                let original = home.path().join("Games/Installed/old.exe");
                let trash = report.intent().retirements[0].to.path.join("old.exe");
                let original_or_trash = if stop < 4 { original } else { trash };
                assert_eq!(fs::read(original_or_trash)?, b"old data");
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated Linux PID namespace for occupancy checks"]
fn multi_volume_partial_commit_and_restore_resume() -> Result<()> {
    for stop in 1..=8 {
        let home = tempfile::tempdir()?;
        setup(home.path(), "volumes")?;
        run_child(home.path(), "volumes", stop, false)?;
        let (db, report) = restart(home.path())?;
        let outcome = finish_operation(&db, &report, |_, _| {
            panic!("retirement registered another installation")
        })?;
        if stop == 1 {
            assert_eq!(outcome, OperationOutcome::Unchanged);
        }
        if stop == 8 {
            assert!(matches!(outcome, OperationOutcome::Retired(_)));
        }
        if (2..8).contains(&stop) {
            assert_eq!(outcome, OperationOutcome::Review);
        }
        for (index, item) in report.intent().retirements.iter().enumerate() {
            let payload = if item.from.path.exists() {
                &item.from.path
            } else {
                &item.to.path
            };
            assert_eq!(fs::read_to_string(payload)?, format!("volume {index}"));
        }
    }
    for stop in 1..=4 {
        let home = tempfile::tempdir()?;
        setup(home.path(), "replace")?;
        run_child(home.path(), "replace", 4, false)?;
        run_child(home.path(), "restore", stop, false)?;
        let (db, report) = restart(home.path())?;
        assert!(report.can_restore());
        let restored = execute_restore(
            begin_restore(
                &db,
                prepare_restore(
                    report.intent(),
                    &Cancellation::default(),
                    &[],
                    &roots(home.path())?,
                )?,
            )?,
            || Ok(()),
        );
        assert_eq!(
            finish_operation(&db, &restored, register)?,
            OperationOutcome::Restored
        );
        assert!(pending_operations(&db)?.is_empty());
        assert_eq!(
            fs::read(home.path().join("Games/Installed/old.exe"))?,
            b"old data"
        );
        assert_eq!(
            fs::read_dir(home.path().join(".local/share/Trash/info"))?.count(),
            0
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated Linux PID namespace for occupancy checks"]
fn info_identity_and_post_retirement_no_space_require_review() -> Result<()> {
    let home = tempfile::tempdir()?;
    setup(home.path(), "replace")?;
    run_child(home.path(), "replace", 5, true)?;
    let (_, report) = restart(home.path())?;
    assert!(report.can_restore());
    let item = &report.intent().retirements[0];
    fs::create_dir(&item.from.path)?;
    fs::write(item.from.path.join("external.exe"), b"external data")?;
    let (_, conflict) = restart(home.path())?;
    assert!(!conflict.can_restore());
    assert!(prepare_restore(
        conflict.intent(),
        &Cancellation::default(),
        &[],
        &roots(home.path())?
    )
    .is_err());
    assert_eq!(
        fs::read(item.from.path.join("external.exe"))?,
        b"external data"
    );
    fs::rename(&item.from.path, home.path().join("external-installation"))?;
    let info = &item.info.location.path;
    fs::rename(info, home.path().join("saved-info"))?;
    fs::copy(home.path().join("saved-info"), info)?;
    let (db, report) = restart(home.path())?;
    assert!(!report.can_restore());
    assert_eq!(
        finish_operation(&db, &report, register)?,
        OperationOutcome::Review
    );
    assert!(prepare_restore(
        report.intent(),
        &Cancellation::default(),
        &[],
        &roots(home.path())?
    )
    .is_err());
    assert!(info.exists());
    assert_eq!(fs::read(item.to.path.join("old.exe"))?, b"old data");
    Ok(())
}
