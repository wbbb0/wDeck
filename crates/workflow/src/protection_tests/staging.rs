use super::*;
use wdeck_protocol::{RemotePath, RemoteSource};

fn remote_fixture() -> Result<(
    tempfile::TempDir,
    Connection,
    Workflow,
    String,
    Job,
    Cancellation,
)> {
    let tmp = tempfile::tempdir()?;
    let db = Connection::open_in_memory()?;
    let lib = tmp.path().join("games");
    fs::create_dir(&lib)?;
    let steam = tmp.path().join("steamapps");
    fs::create_dir(&steam)?;
    let mut w = Workflow::open_protected(
        &db,
        lib.clone(),
        tmp.path().join("art"),
        vec![steam.clone()],
    )?;
    let mut t = Task::new(lib.clone());
    t.step = Step::Preparing;
    t.mode = Some(ImportMode::Copy);
    let key = task_key(t.id);
    let src = storage::download::input_path(&lib, t.id, ImportMode::Copy, true, "test")?;
    let plan = ImportPlan {
        source: src.clone(),
        destination: None,
        library_root: lib.clone(),
        mode: ImportMode::Copy,
    };
    let job = storage::create_prepared_idempotent(
        &db,
        t.id,
        storage::prepare_job_creation_with_source_kind(
            plan,
            None,
            Some(storage::SourceKind::Directory),
        )?,
    )?;
    t.source = Some(src.clone());
    t.source_directory = Some(true);
    t.prepared = Some(std::sync::Arc::new(job.clone()));
    t.remote = Some(RemoteSource {
        location: RemotePath {
            key: "fake".into(),
            revision: 1,
            parts: vec!["share".into(), "test".into()],
        },
        directory: true,
    });
    save(&db, &key, &t)?;
    w.tasks.insert(key.clone(), t);

    let active = Active::new(
        key.clone(),
        &Work::Prepare(job.clone(), vec![]),
        w.protection_epoch,
    );
    let token = active.cancel.clone();
    w.network.active = Some(active);
    Ok((tmp, db, w, key, job, token))
}

fn deliver(w: &mut Workflow, db: &Connection, event: WorkerEvent) -> Result<()> {
    w.handle(db, event, |_, _, _| panic!("preparation never publishes"))?;
    Ok(())
}

#[test]
fn catalog_refresh_during_download_keeps_the_payload_and_editor() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let (tmp, db, mut w, key, job, token) = remote_fixture()?;
    let src = job.plan.source.clone();
    let steam = tmp.path().join("steamapps");
    let other = steam.join("common/other");
    let prepared = storage::download::prepare(
        &job,
        &storage::WorkOptions::default(),
        &token,
        std::slice::from_ref(&steam),
        |sink| {
            sink.file(Path::new("first.exe"), |write| write(&vec![0u8; 1048576]))?;
            let task = w.task(&key)?;
            task.entry = Some("first.exe".into());
            task.name = "已编辑".into();
            task.art.cover = "/synthetic/card.png".into();
            fs::create_dir_all(&other)?;
            w.set_protected_roots(vec![steam.clone(), other.clone()])?;
            assert!(!token.is_cancelled());
            deliver(
                &mut w,
                &db,
                WorkerEvent {
                    key: key.clone(),
                    completion: Completion::Progress(
                        token.clone(),
                        storage::Progress {
                            total: None,
                            phase: storage::WorkPhase::Copy,
                            bytes: 1048576,
                            entries: 1,
                            download: None,
                        },
                    ),
                },
            )?;
            assert_eq!(w.tasks[&key].progress.unwrap().bytes, 1048576);
            assert!(w.import_tile(&key).is_none());
            assert_eq!(w.tasks[&key].art.cover, "/synthetic/card.png");
            assert_eq!(w.tasks[&key].name, "已编辑");
            assert_eq!(w.import_header(&key).unwrap().total, None);
            sink.file(Path::new("second.bin"), |write| write(b"ok"))?;
            Ok(())
        },
    )?;
    let inode = src.join("first.exe").metadata()?.ino();
    // A late receipt must not steal the current transfer slot.
    let mut old = job.clone();
    old.generation -= 1;
    deliver(
        &mut w,
        &db,
        WorkerEvent {
            key: key.clone(),
            completion: Completion::Prepare(Box::new(old), vec![], Err(anyhow!("late"))),
        },
    )?;
    assert!(w.network.active.is_some());
    deliver(
        &mut w,
        &db,
        WorkerEvent {
            key: key.clone(),
            completion: Completion::Prepare(Box::new(job.clone()), vec![], Ok(Box::new(prepared))),
        },
    )?;
    let status = w.page(&key).unwrap().import.unwrap();
    assert!(status.phase.contains("复核"));
    assert_eq!(status.done, Some(1048576));
    assert_eq!(status.speed, None);
    assert!(w.network.active.is_none());
    let check = super::pending_worker(&w)?;
    w.set_protected_roots(vec![steam, other, tmp.path().join("another")])?;
    deliver(&mut w, &db, check)?;
    let check = super::pending_worker(&w)?;
    deliver(&mut w, &db, check)?;
    assert!(!w.busy());
    assert_eq!(storage::load(&db, job.id)?.unwrap().state, JobState::Ready);
    assert_eq!(src.join("first.exe").metadata()?.ino(), inode);
    assert_eq!(w.tasks[&key].entry.as_deref(), Some(Path::new("first.exe")));
    assert_eq!(w.tasks[&key].name, "已编辑");
    Ok(())
}

#[test]
fn unrelated_refresh_leaves_both_transfer_lanes_live_but_not_move_authority() -> Result<()> {
    let (tmp, _db, mut w, _, mut job, network) = remote_fixture()?;
    job.plan.mode = ImportMode::ExtractRar;
    let local = Active::new("local".into(), &Work::Prepare(job.clone(), vec![]), 0);
    let local_token = local.cancel.clone();
    w.active = Some(local);
    w.set_protected_roots(vec![tmp.path().join("sibling")])?;
    assert!(!network.is_cancelled() && !local_token.is_cancelled());
    job.plan.mode = ImportMode::Move;
    let strict = Active::new("move".into(), &Work::Prepare(job, vec![]), 1);
    let move_token = strict.cancel.clone();
    w.active = Some(strict);
    w.set_protected_roots(vec![])?;
    assert!(move_token.is_cancelled());
    assert!(!network.is_cancelled());
    Ok(())
}

#[test]
fn real_download_error_is_not_swallowed_by_catalog_refresh() -> Result<()> {
    let (tmp, db, mut w, key, job, _) = remote_fixture()?;
    w.set_protected_roots(vec![tmp.path().join("new")])?;
    deliver(
        &mut w,
        &db,
        WorkerEvent {
            key: key.clone(),
            completion: Completion::Prepare(
                Box::new(job),
                vec![],
                Err(wdeck_protocol::NetworkError::Invalid.into()),
            ),
        },
    )?;
    assert!(!w.busy());
    assert_eq!(
        w.tasks[&key].network_error,
        Some(wdeck_protocol::NetworkError::Invalid)
    );
    assert!(w.tasks[&key].import_failed());
    assert!(w.has_card(&key));
    assert!(w.import_tile(&key).is_none());
    w.show_pending_failure(&key);
    let page = w.page(&key).unwrap();
    assert!(page.field("failure-dismiss").is_some());
    w.back(&db, &key)?;
    assert!(w.page(&key).unwrap().field("failure-dismiss").is_none());
    w.open_details(&key);
    let reopened = w.page(&key).unwrap();
    assert!(reopened.field("failure-dismiss").is_some());
    assert!(reopened.revision > page.revision);
    Ok(())
}

#[test]
fn cancel_or_continuous_churn_during_local_recheck_never_recopies() -> Result<()> {
    use super::{pending_job, pending_worker};
    for cancel in [true, false] {
        let tmp = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let lib = tmp.path().join("games");
        fs::create_dir(&lib)?;
        let src = tmp.path().join("source");
        fs::create_dir(&src)?;
        fs::write(src.join("only.exe"), b"test")?;
        let art = tmp.path().join("art");
        let key = pending_job(&db, &lib, &art, &src, &lib)?;
        let mut w = Workflow::open(&db, lib.clone(), art)?;
        let id = w.tasks[&key].id;
        for pass in 0..=MAX_STAGING_RECHECKS {
            let event = pending_worker(&w)?;
            assert_eq!(w.active.as_ref().unwrap().staging_pass, Some(pass));
            w.set_protected_roots(vec![tmp.path().join(format!("other-{pass}"))])?;
            if pass == 1 && cancel {
                w.cancel(&db, &key)?;
                deliver(&mut w, &db, event)?;
                let cleanup = w.events().recv_timeout(std::time::Duration::from_secs(5))?;
                assert!(matches!(cleanup.completion, Completion::Cleanup(..)));
                deliver(&mut w, &db, cleanup)?;
                assert_eq!(storage::load(&db, id)?.unwrap().state, JobState::Cancelled);
                break;
            }
            deliver(&mut w, &db, event)?;
        }
        assert!(!w.busy());
        if !cancel {
            assert!(w.tasks[&key]
                .failure_detail
                .as_deref()
                .unwrap()
                .contains("持续变化"));
        }
        assert_eq!(fs::read(src.join("only.exe"))?, b"test");
    }
    Ok(())
}
