use super::*;
pub(super) fn memory() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE preferences(name TEXT PRIMARY KEY,value TEXT NOT NULL)")?;
    install_schema(&db)?;
    Ok(db)
}
#[test]
fn exit_requires_a_saved_checkpoint_or_an_explicit_restart_warning() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = memory()?;
    let mut state = State::load(&db)?;
    state.live = true;
    let id = state.add(
        &db,
        "https://example.invalid/example",
        "",
        Destination::select(dir.path())?,
        false,
    )?;
    let t = &mut state.tasks[0];
    assert!(t.exit_detail().unwrap().contains("尚未发出"));
    t.record.issued = true;
    assert!(t.exit_detail().unwrap().contains("单次请求已使用"));
    t.record.replay = true;
    t.record.resumable = true;
    assert!(t.exit_detail().unwrap().contains("从头下载"));
    db.execute_batch("PRAGMA query_only=ON")?;
    assert!(!t.save(&db));
    state.pause(None);
    assert!(state.pending_write() && !state.drained());
    db.execute_batch("PRAGMA query_only=OFF")?;
    state.schedule(&db);
    assert!(state.drained() && !state.pending_write());
    assert!(State::load(&db)?.get(id).unwrap().needs_reset());
    Ok(())
}

#[test]
fn only_explicit_grants_survive_as_requests() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dest = Destination::select(dir.path())?;
    let db = memory()?;
    let mut s = State::load(&db)?;
    let signed = "https://example.invalid/file%20name.zip?session=transient#hidden";
    assert!(s.add(&db, signed, "", dest.clone(), false).is_err());
    s.live = true;
    let single = s.add(
        &db,
        "https://example.invalid/plain",
        "",
        dest.clone(),
        false,
    )?;
    let secret = s.add(&db, signed, "", dest.clone(), true)?;
    let never = s.add(&db, "https://example.invalid/new", "", dest.clone(), false)?;
    let attempted = s.tasks.iter_mut().find(|t| t.id() == single).unwrap();
    attempted.record.issued = true;
    assert!(attempted.save(&db));
    assert_eq!(s.duplicate(signed, &dest)?, Some(secret));
    let detail: Vec<u8> = db.query_row(
        "SELECT detail FROM downloads WHERE id=?1",
        [secret.to_string()],
        |r| r.get(0),
    )?;
    assert!(!String::from_utf8(detail)?.contains("transient"));
    let mut s = State::load(&db)?;
    s.schedule(&db);
    assert!(!s.busy() && s.count() == 0);
    assert!(s.get(secret).unwrap().needs_link());
    assert!(s.get(single).unwrap().needs_reset());
    s.live = true;
    assert_eq!(s.resume(None), 2);
    assert!(s.get(never).unwrap().live());
    assert_eq!(s.count(), 1);
    s.close();
    s.invalidate();
    s.sleep(true);
    s.sleep(false);
    s.schedule(&db);
    assert!(!s.busy() && s.count() == 0);
    Ok(())
}
#[test]
fn publish_intent_recovers_even_after_one_shot_link_is_gone() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    use std::io::Write;
    let dir = tempfile::tempdir()?;
    let dest = Destination::select(dir.path())?;
    let db = memory()?;
    let mut s = State::load(&db)?;
    s.live = true;
    let id = s.add(
        &db,
        "https://example.invalid/payload?once=1",
        "",
        dest.clone(),
        false,
    )?;
    let (stage, mut fd) = dest.create(id, 1)?;
    fd.write_all(b"abc")?;
    fd.sync_all()?;
    drop(fd);
    let t = &mut s.tasks[0];
    t.record.issued = true;
    t.record.bytes = 3;
    t.record.plan = Some(stage.plan("payload", 3)?);
    t.record.stage = Some(stage);
    assert!(t.save(&db));
    let mut s = State::load(&db)?;
    s.schedule(&db);
    s.io_done(&db, s.io.recv_timeout(Duration::from_secs(3))?)?;
    s.schedule(&db);
    assert!(!dir.path().join("payload").exists());
    assert!(!s.busy());
    s.live = true;
    assert_eq!(s.resume(Some(id)), 0);
    s.schedule(&db);
    assert!(matches!(
        s.io.recv_timeout(Duration::from_secs(3))?.result,
        work::Finish::Published(_)
    ));
    // Crash before recording success. Reconcile without network or a run permit.
    let mut s = State::load(&db)?;
    s.schedule(&db);
    s.io_done(&db, s.io.recv_timeout(Duration::from_secs(3))?)?;
    assert!(s.get(id).unwrap().done());
    s.clear_history(&db, None)?;
    assert_eq!(std::fs::read(dir.path().join("payload"))?, b"abc");
    Ok(())
}
#[test]
fn closed_success_and_recovered_volume_do_not_repeat_a_one_shot() -> Result<()> {
    use std::io::Write;
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let dest = Destination::select(dir.path())?;
    let db = memory()?;
    let mut s = State::load(&db)?;
    s.live = true;
    let id = s.add(
        &db,
        "https://example.invalid/payload?once=1",
        "",
        dest.clone(),
        false,
    )?;
    let (stage, mut fd) = dest.create_fresh(id, 1)?;
    fd.write_all(b"abc")?;
    let seal = wdeck_storage::downloads::Seal::capture(&fd, 3)?;
    drop(fd);
    let t = &mut s.tasks[0];
    t.record.issued = true;
    t.record.stage = Some(stage);
    t.op = Op::Stopping;
    t.token = 5;
    t.permit = false;
    s.live = false;
    s.receive(
        &db,
        transfer::Event::Finished {
            token: 5,
            lost: false,
            result: Ok((
                http::Outcome {
                    bytes: 3,
                    workers: 1,
                    filename: None,
                },
                Box::new(seal),
            )),
        },
    );
    let mut s = State::load(&db)?;
    assert!(!s.get(id).unwrap().needs_reset() && !s.get(id).unwrap().needs_link());
    assert!(s.tasks[0].record.seal.is_some());
    s.live = true;
    assert_eq!(s.resume(None), 0);
    s.schedule(&db);
    assert_eq!(s.tasks[0].op, Op::Plan);
    s.close();
    s.io_done(&db, s.io.recv_timeout(Duration::from_secs(3))?)?;
    let mut s = State::load(&db)?;
    s.tasks[0].op = Op::Recover;
    s.tasks[0].token = 6;
    s.io_done(
        &db,
        work::Report {
            token: 6,
            result: work::Finish::Failed(Problem::Volume),
        },
    )?;
    assert!(!s.tasks[0].recovered && s.tasks[0].wait.is_some());
    s.tasks[0].wait = None;
    s.schedule(&db);
    s.io_done(&db, s.io.recv_timeout(Duration::from_secs(3))?)?;
    assert!(s.tasks[0].recovered && s.tasks[0].record.problem.is_none());
    assert!(!s.tasks[0].live());
    s.live = true;
    assert_eq!(s.resume(None), 0);
    s.schedule(&db);
    s.io_done(&db, s.io.recv_timeout(Duration::from_secs(3))?)?;
    assert_eq!(std::fs::read(dir.path().join("payload"))?, b"abc");
    Ok(())
}

#[test]
fn cooldown_applies_to_fresh_jobs_and_survives_priority_and_network_change() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dest = Destination::select(dir.path())?;
    let db = memory()?;
    let mut s = State::load(&db)?;
    s.live = true;
    let id = s.add(
        &db,
        "https://example.invalid:443/one",
        "",
        dest.clone(),
        true,
    )?;
    s.tasks[0].op = Op::Fetch;
    s.tasks[0].token = 8;
    s.receive(
        &db,
        transfer::Event::Finished {
            token: 8,
            lost: false,
            result: Err(http::Error::Http {
                status: 429,
                retry_after: Some(Duration::from_secs(50)),
            }),
        },
    );
    s.add(&db, "https://example.invalid/two", "", dest, true)?;
    s.prioritize(id);
    s.invalidate();
    s.schedule(&db);
    assert!(!s.busy());
    assert!(s.tasks.iter().all(|t| t
        .wait
        .is_some_and(|until| until > Instant::now() + Duration::from_secs(45))));
    Ok(())
}

#[test]
fn links_require_web_urls_and_never_keep_fragments() {
    for url in [
        "file:///some/file",
        "ftp://example.invalid/file",
        "https://user:password@example.invalid/",
        "https://example.invalid/a b",
        "http://example.invalid:0",
    ] {
        assert!(Link::parse(url).is_err());
    }
    let l = Link::parse("https://example.invalid/a%20b#private").unwrap();
    assert_eq!(l.name, "a b");
    assert_eq!(l.url, "https://example.invalid/a%20b");
}
