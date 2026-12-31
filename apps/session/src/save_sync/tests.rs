use super::*;

fn fixture(root: &std::path::Path) -> Result<db::Record> {
    let mut game = crate::tasks::tests::steam_record();
    fs::create_dir_all(root)?;
    fs::write(root.join("game"), "test")?;
    game.install.root = root.into();
    game.install.origin = Some(wdeck_storage::RootIdentity::capture(root)?);
    game.install.entry = "game".into();
    game.steam = None;
    game.install.runner = Runner::Native;
    game.last_played = 1;
    game.available = true;
    Ok(game)
}

#[test]
fn changing_remote_identity_does_not_inherit_another_servers_ancestry() {
    let target = RemotePath {
        key: "abc".into(),
        revision: 1,
        parts: vec!["data".into()],
    };
    let mut track = Track {
        disabled: true,
        target: Some(target.clone()),
        pair: Pair {
            group: Some(Uuid::new_v4()),
            pending: true,
            ..Default::default()
        },
        ..Default::default()
    };
    track.bind(&Some(target.clone()));
    assert!(track.pair.pending);
    track.bind(&Some(RemotePath {
        revision: 2,
        ..target
    }));
    assert!(!track.pair.pending && track.pair.group.is_none() && track.disabled);
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_launch_denies_failures_and_late_downloads() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (signals, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(
        crate::pages::fixture_paths(temp.path())?,
        false,
        signals,
        updates,
    )?;
    crate::pages::present_actor(&mut core, Role::Home)?;
    let game = fixture(&temp.path().join("install"))?;
    let id = game.install.id;
    core.games.push(game.clone());
    assert!(!core.save_config.enabled);
    core.prefetch_game(id);
    core.sync_tick()?;
    assert!(core.sync.active.is_empty() && core.sync.queue.is_empty());
    core.save_config.enabled = true;
    core.save_config.target = Some(RemotePath {
        key: "missing".into(),
        revision: 1,
        parts: vec![],
    });
    core.sync.initial = false;
    assert!(core
        .save_badge(&crate::tasks::tests::steam_record())
        .is_none());
    core.game_action(&game.id(), GameAction::Play)?;
    let intent = core.sync.launch.context("not gated")?.1;
    let serial = core.sync.active[&id].serial;
    let answer = core.sync.rx.recv_timeout(Duration::from_secs(8))?;
    // Simulate an actual failed NAS lookup even under the isolated namespace.
    drop(answer);
    core.sync_message(Message::Done(
        serial,
        Box::new(Err(worker::Failure {
            message: "连接超时",
            local: Some(false),
        })),
    ))?;
    assert!(core.launch_active(id, intent));
    assert!(!core.pending_launch.contains_key(&game.id()));
    let p = core.sync_dialog(id);
    assert_eq!(p.cursor, "sync.retry");
    assert_eq!(p.field("sync.local").unwrap().label, "从头开始");
    assert_eq!(
        p.field("sync.local").unwrap().footer.as_ref().unwrap().nav,
        Nav::X
    );
    assert_eq!(
        p.field("sync.back").unwrap().footer.as_ref().unwrap().nav,
        Nav::B
    );
    core.sync.initial = true;
    core.sync.next_tick = Instant::now();
    core.sync.details.get_mut(&id).unwrap().retry = Some(Instant::now());
    core.control.snapshot.wifi_name = Some("reconnected".into());
    core.sync_tick()?;
    assert!(core.sync.queue.is_empty() && core.sync.active.is_empty());
    assert_eq!(core.sync_dialog(id).cursor, "sync.retry");
    assert!(core.launch_active(id, intent));
    assert!(!core.pending_launch.contains_key(&game.id()));
    core.sync_back(Role::Home, id)?;
    assert!(core.sync.launch.is_none() && core.monitor.launch_intent.is_none());
    let proof = apply_proof(core.save_config.device)?;
    let (grant, reply) = bounded(1);
    core.sync_message(Message::Commit(serial, Box::new(proof.clone()), grant))?;
    assert_ne!(reply.try_recv(), Ok(true));
    core.game_action(&game.id(), GameAction::Play)?;
    let restarted = core.sync.active[&id].serial;
    assert_ne!(serial, restarted);
    core.games[0].install.position_version += 1;
    let (grant, reply) = bounded(1);
    core.sync_message(Message::Commit(restarted, Box::new(proof), grant))?;
    assert_eq!(reply.try_recv(), Ok(false));
    core.sync_message(core.sync.rx.recv_timeout(Duration::from_secs(8))?)?;
    assert!(core.sync.launch.is_none() && !core.pending_launch.contains_key(&game.id()));
    core.games[0] = game;
    core.sync_all(false)?;
    assert!(core.sync.manual_all.is_some());
    core.sync.cancel(id);
    core.sync.next_tick = Instant::now();
    core.sync_tick()?;
    assert!(core.sync.manual_all.is_none());
    core.prefetch_game(id);
    core.save_config.enabled = false;
    core.sync_config_changed()?;
    assert!(core.sync.queue.is_empty() && core.save_badge(&core.games[0]).is_none());

    // Re-enter from a clean home and exercise Retry and explicit local play.
    // Intercept the run queue so the fixture can never launch a real process.
    let (capture, launched) = bounded(2);
    core.run.requests = capture;
    core.save_config.enabled = true;
    core.sync.initial = false;
    let key = core.games[0].id();
    core.game_action(&key, GameAction::Play)?;
    let launch = core.sync.launch.context("launch after cancel")?;
    for attempt in 0..2 {
        let serial = core.sync.active[&id].serial;
        drop(core.sync.rx.recv_timeout(Duration::from_secs(8))?);
        core.sync_message(Message::Done(
            serial,
            Box::new(Err(worker::Failure {
                message: "未能连接服务器",
                local: Some(false),
            })),
        ))?;
        assert!(launched.is_empty());
        assert_eq!(core.sync.launch, Some(launch));
        assert_eq!(core.sync_dialog(id).cursor, "sync.retry");
        core.sync_field(
            Role::Home,
            id,
            if attempt == 0 {
                "sync.retry"
            } else {
                "sync.local"
            },
            "",
        )?;
        assert_ne!(core.sync.active[&id].serial, serial);
    }
    core.sync_message(core.sync.rx.recv_timeout(Duration::from_secs(8))?)?;
    assert!(core.sync.launch.is_none());
    assert!(matches!(
        launched.try_recv(),
        Ok(crate::run::Start::Game(..))
    ));
    assert!(launched.is_empty() && core.sync.launched.contains_key(&id));
    Ok(())
}

fn apply_proof(device: Uuid) -> Result<CommitProof> {
    Ok(serde_json::from_value(serde_json::json!({
        "group": Uuid::new_v4(), "device":device, "version":"a".repeat(64),
        "tree":"b".repeat(64), "publication":null
    }))?)
}

fn actor(temp: &tempfile::TempDir) -> Result<(Core, Uuid)> {
    ensure!(enabled("WD_ISOLATED"));
    let (signals, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(
        crate::pages::fixture_paths(temp.path())?,
        false,
        signals,
        updates,
    )?;
    let game = fixture(&temp.path().join("install"))?;
    let id = game.install.id;
    core.games.push(game);
    core.save_config.enabled = true;
    core.save_config.target = Some(RemotePath {
        key: "missing".into(),
        revision: 1,
        parts: vec![],
    });
    core.sync.initial = false;
    Ok((core, id))
}

fn failure(serial: u64) -> Message {
    Message::Done(
        serial,
        Box::new(Err(worker::Failure {
            message: "test transport error",
            local: Some(false),
        })),
    )
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_network_failure_never_writes_or_strands_launch() -> Result<()> {
    for readonly in [false, true] {
        let temp = tempfile::tempdir()?;
        let (mut core, id) = actor(&temp)?;
        crate::pages::present_actor(&mut core, Role::Home)?;
        core.game_action(&id.to_string(), GameAction::Play)?;
        let intent = core.sync.launch.context("not gated")?.1;
        let serial = core.sync.active[&id].serial;
        drop(core.sync.rx.recv_timeout(Duration::from_secs(8))?);
        let other = rusqlite::Connection::open(core.db.path().unwrap())?;
        if readonly {
            core.db.execute_batch("PRAGMA query_only=ON")?;
        } else {
            other.execute_batch("BEGIN IMMEDIATE")?;
        }
        let writes = core.db.total_changes();
        let start = Instant::now();
        core.sync_message(failure(serial))?;
        let elapsed = start.elapsed();
        println!(
            "readonly={readonly} elapsed={elapsed:?} writes={}",
            core.db.total_changes() - writes
        );
        assert_eq!(writes, core.db.total_changes());
        assert!(elapsed < Duration::from_millis(250));
        assert!(core.launch_active(id, intent));
        assert_eq!(core.sync_dialog(id).cursor, "sync.retry");
        assert!(core.sync.active.is_empty());
        assert!(core.sync_dialog(id).field("sync.local").is_some());
        assert!(core.sync_dialog(id).field("sync.back").is_some());
        let mut track = core.track(id);
        track.pair.pending = true;
        let start = Instant::now();
        assert!(!core.save_track(id, track.clone())?);
        assert!(start.elapsed() < Duration::from_millis(250));
        assert!(!core.track(id).pair.pending);
        drop(other);
        core.db.execute_batch("PRAGMA query_only=OFF")?;
        assert!(core.save_track(id, track.clone())?);
        assert!(core.save_track(id, track.clone())?);
        assert_eq!(core.db.total_changes(), writes + 1);
        assert_eq!(State::open(&core.db)?.tracks[&id], track);
        core.sync_back(Role::Home, id)?;
        assert!(core.sync.launch.is_none());
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_resume_reappearing_pending_even_outside_recent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut core, id) = actor(&temp)?;
    let game = core.games[0].clone();
    let mut track = core.track(id);
    track.pair.pending = true;
    assert!(core.save_track(id, track)?);
    core.sync.details.entry(id).or_default().retry = Some(Instant::now());
    for hide in [true, false] {
        let mut unavailable = game.clone();
        unavailable.hidden = hide;
        unavailable.available = hide;
        core.game_sync_reload(std::slice::from_ref(&unavailable));
        core.games = vec![unavailable];
        assert!(core.sync.queue.is_empty());
        core.game_sync_reload(std::slice::from_ref(&game));
        core.games = vec![game.clone()];
        core.game_sync_reload(std::slice::from_ref(&game));
        assert_eq!(core.sync.queue.len(), 1);
        assert_eq!(core.sync.queue[0], (id, Kind::Upload, None));
    }
    core.sync.retry = Instant::now();
    core.sync.next_tick = Instant::now();
    core.sync_tick()?;
    let active = &core.sync.active[&id];
    assert_eq!(active.kind, Kind::Upload);
    assert_eq!(Some(&active.target), core.save_config.target.as_ref());
    let serial = active.serial;
    let mut moved = fixture(&temp.path().join("other"))?;
    moved.install.id = id;
    moved.install.position_version += 1;
    core.game_sync_reload(std::slice::from_ref(&moved));
    core.games = vec![moved.clone()];
    assert!(core.sync.active[&id].stop.is_cancelled());
    assert_eq!(core.sync.queue[0], (id, Kind::Upload, None));
    drop(core.sync.rx.recv_timeout(Duration::from_secs(8))?);
    core.sync_message(failure(serial))?;
    assert_eq!(core.sync.active[&id].install.as_ref(), Some(&moved.install));
    assert_ne!(core.sync.active[&id].serial, serial);
    core.sync_message(failure(serial))?;
    assert_eq!(core.sync_status(id).kind, GameTaskKind::Uploading);
    core.sync_message(core.sync.rx.recv_timeout(Duration::from_secs(8))?)?;
    assert!(core.sync.details[&id].retry.is_some());
    for i in 0..16 {
        let mut newer = game.clone();
        newer.install.id = Uuid::new_v4();
        newer.last_played = i + 10;
        core.games.push(newer);
    }
    core.sync = State::open(&core.db)?;
    core.enqueue_library(Kind::Prefetch);
    assert_eq!(
        core.sync
            .queue
            .iter()
            .filter(|(_, k, _)| *k == Kind::Prefetch)
            .count(),
        12
    );
    assert_eq!(
        core.sync
            .queue
            .iter()
            .filter(|(g, k, _)| *g == id && *k == Kind::Upload)
            .count(),
        1
    );
    core.save_config.enabled = false;
    core.sync_config_changed()?;
    assert!(core.sync.queue.is_empty());
    core.save_config.enabled = true;
    core.sync_config_changed()?;
    core.enqueue_library(Kind::Prefetch);
    assert_eq!(
        core.sync
            .queue
            .iter()
            .filter(|(g, k, _)| *g == id && *k == Kind::Upload)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn full_or_ignored_writes_do_not_count_as_durable() -> Result<()> {
    let db = rusqlite::Connection::open_in_memory()?;
    db::configure(&db)?;
    assert!(db::save_preference(&db, "test", &"initial")?);
    db.execute_batch(
        "CREATE TRIGGER omit BEFORE UPDATE ON preferences BEGIN SELECT RAISE(IGNORE); END;",
    )?;
    assert!(!db::save_preference(&db, "test", &"ignored")?);
    db.execute_batch("DROP TRIGGER omit; PRAGMA max_page_count=1")?;
    assert!(!db::save_preference(&db, "test", &"x".repeat(1024 * 1024))?);
    assert_eq!(db::preference::<String>(&db, "test")?.unwrap(), "initial");
    assert!(db.is_autocommit());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_failed_exit_keeps_ancestry_and_retries_after_unlock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut core, id) = actor(&temp)?;
    let mut track = core.track(id);
    track.pair.base = Some(wdeck_saves::sync::launch_base(
        Uuid::new_v4(),
        None,
        None,
        &Cancellation::default(),
    )?);
    assert!(core.save_track(id, track.clone())?);
    let run = Uuid::new_v4();
    core.pending_player.insert(id.to_string(), run);
    core.sync
        .launched
        .insert(id, core.save_config.target.clone().unwrap());
    let other = rusqlite::Connection::open(core.db.path().unwrap())?;
    other.execute_batch("BEGIN IMMEDIATE")?;
    let start = Instant::now();
    core.runtime(crate::run::Update::PlayerSettled {
        task: id.to_string(),
        run,
        result: Ok(()),
    })?;
    let elapsed = start.elapsed();
    println!("locked PlayerSettled elapsed={elapsed:?}");
    assert!(elapsed < Duration::from_millis(250));
    assert!(!core.pending_player.contains_key(&id.to_string()));
    assert!(core.missed_play(id));
    assert_eq!(core.track(id), track);
    assert_eq!(core.sync_status(id).kind, GameTaskKind::Failed);
    drop(other);
    core.sync.details.get_mut(&id).unwrap().retry = Some(Instant::now());
    core.sync.retry = Instant::now();
    core.sync.next_tick = Instant::now();
    core.sync_tick()?;
    assert_eq!(core.sync.active[&id].kind, Kind::Inspect);
    assert!(!core.missed_play(id));
    let restored = State::open(&core.db)?;
    assert_eq!(restored.tracks[&id].pair.base, track.pair.base);
    assert_eq!(restored.tracks[&id].pair.review, Some(Review::Compare));
    assert!(restored.tracks[&id].pair.pending);
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_publication_grant_and_lost_final_write_recover_by_inspection() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let paths = crate::pages::fixture_paths(temp.path())?;
    let info = ConnectionInfo {
        key: Uuid::new_v4().to_string(),
        revision: 1,
        label: "fixture".into(),
        endpoint: Endpoint {
            host: "example.invalid".into(),
            port: 445,
            protocol: NetworkProtocol::Smb {
                share: "games".into(),
                domain: String::new(),
            },
            ..Default::default()
        },
        ..Default::default()
    };
    db::set(&paths.database()?, "network_connections", &[&info])?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    let game = fixture(&temp.path().join("install"))?;
    let id = game.install.id;
    core.games.push(game.clone());
    let target = info.root();
    core.save_config.enabled = true;
    core.save_config.target = Some(target.clone());
    assert!(core.save_config.store(&core.db)?);
    let proof = apply_proof(core.save_config.device)?;
    let login = core.network.sync_remote(&target)?.login_revision();
    let active = |serial| Active {
        serial,
        kind: Kind::Manual,
        target: target.clone(),
        install: Some(game.install.clone()),
        login: Some(login.clone()),
        stop: Cancellation::default(),
        started: Instant::now(),
        committing: false,
        denied: false,
        intent: None,
    };
    let commit = |core: &mut Core, serial| -> Result<bool> {
        let (grant, rx) = bounded(1);
        core.sync_message(Message::Commit(serial, Box::new(proof.clone()), grant))?;
        Ok(rx.try_recv()?)
    };
    let writes = core.db.total_changes();
    let mut revoked = active(9);
    // The catalog entry still exists, but the originating login is gone.
    let old_pool = wdeck_remote::Pool::default();
    revoked.login = Some(old_pool.access(&info).login_revision());
    old_pool.disconnect(&info.key);
    core.sync.active.insert(id, revoked);
    assert!(!commit(&mut core, 9)?);
    core.sync_message(failure(9))?;
    assert_eq!(core.sync_status(id).kind, GameTaskKind::Failed);
    core.sync.active.insert(id, active(10));
    core.db.execute_batch("PRAGMA query_only=ON")?;
    assert!(!commit(&mut core, 10)?);
    core.sync_message(failure(10))?;
    assert!(core.track(id).pair.review.is_none());
    assert_eq!(writes, core.db.total_changes());
    core.db.execute_batch("PRAGMA query_only=OFF")?;
    core.sync.active.insert(id, active(11));
    assert!(commit(&mut core, 11)?);
    assert!(commit(&mut core, 11)?);
    assert_eq!(writes + 1, core.db.total_changes());
    let recorded = core.track(id);
    assert!(matches!(recorded.pair.review, Some(Review::Commit { .. })));
    assert_eq!(State::open(&core.db)?.tracks[&id], recorded);
    let outcome: Outcome = serde_json::from_value(serde_json::json!({
        "status":"Downloaded", "heads":[], "undo":[],
        "base": {"game":proof.group(),"parent":"a".repeat(64),"tree":"b".repeat(64),"start":{"tree":"b".repeat(64)}},
        "ticket":{"game":proof.group(),"device":core.save_config.device,"heads":[]}
    }))?;
    let done = |serial| {
        Message::Done(
            serial,
            Box::new(Ok(Reply::Checked {
                group: proof.group(),
                result: Box::new(outcome.clone()),
                peers: vec![],
                registered: true,
                local_description: String::new(),
                local: true,
            })),
        )
    };
    core.db.execute_batch("PRAGMA query_only=ON")?;
    core.sync_message(done(11))?;
    assert_eq!(core.sync_status(id).kind, GameTaskKind::Failed);
    assert_eq!(core.track(id), recorded);
    assert!(core.sync.details[&id].retry.is_some());
    core.db.execute_batch("PRAGMA query_only=OFF")?;
    core.sync = State::open(&core.db)?;
    core.enqueue_library(Kind::Prefetch);
    assert_eq!(core.sync.queue.pop_front(), Some((id, Kind::Inspect, None)));
    core.sync.active.insert(id, active(12));
    core.sync.active.get(&id).unwrap().stop.cancel();
    assert!(!commit(&mut core, 12)?);
    core.sync.details.entry(id).or_default().task =
        Some(card(GameTaskKind::Conflict, "new decision"));
    core.sync_message(done(12))?;
    assert_eq!(core.sync_status(id).detail, "new decision");
    assert_eq!(core.track(id), recorded);
    // Inspecting an unresolved grant during a manual batch may establish a
    // pending upload. No version was published by that check.
    let mut batch = active(17);
    batch.kind = Kind::Batch;
    core.sync.active.insert(id, batch);
    core.sync.manual_all = Some((HashSet::from([id]), 0));
    let mut ahead = done(17);
    if let Message::Done(_, reply) = &mut ahead {
        if let Ok(Reply::Checked { result, .. }) = reply.as_mut() {
            result.status = SyncStatus::Ahead;
        }
    }
    core.sync_message(ahead)?;
    assert_eq!(core.sync_summary(), "有 1 款游戏需要处理");
    assert!(core.track(id).pair.pending);
    assert!(core.sync.details[&id].retry.is_some());
    assert_eq!(core.db.total_changes(), writes + 2);
    assert!(core.save_track(id, recorded.clone())?);
    let before_inspection = core.db.total_changes();
    let mut inspection = active(13);
    inspection.kind = Kind::Inspect;
    core.sync.active.insert(id, inspection);
    assert!(!commit(&mut core, 13)?);
    let mut checked = done(13);
    if let Message::Done(_, reply) = &mut checked {
        if let Ok(Reply::Checked { result, .. }) = reply.as_mut() {
            result.status = SyncStatus::Current;
        }
    }
    core.sync_message(checked)?;
    assert!(core.track(id).pair.review.is_none());
    assert_eq!(core.track(id).pair.base, outcome.base);
    assert_eq!(core.db.total_changes(), before_inspection + 1);
    let saved = core.track(id);
    let mut current = outcome.clone();
    current.status = SyncStatus::Current;
    for serial in 14..16 {
        let mut prefetch = active(serial);
        prefetch.kind = Kind::Prefetch;
        core.sync.active.insert(id, prefetch);
        core.sync_message(Message::Done(
            serial,
            Box::new(Ok(Reply::Checked {
                group: proof.group(),
                result: Box::new(current.clone()),
                peers: vec![],
                registered: true,
                local_description: String::new(),
                local: true,
            })),
        ))?;
    }
    assert_eq!(core.track(id), saved);
    assert_eq!(core.db.total_changes(), before_inspection + 1);
    // Even a well-formed late local fallback cannot erase the known ancestor.
    let mut local = active(16);
    local.kind = Kind::Local;
    core.sync.active.insert(id, local);
    core.sync_message(Message::Done(16, Box::new(Ok(Reply::Local(None, None)))))?;
    assert_eq!(core.track(id).pair.base, saved.pair.base);
    assert_eq!(core.track(id).pair.review, Some(Review::Compare));
    let other = RemotePath {
        parts: vec!["other".into()],
        ..target
    };
    core.save_config.target = Some(other);
    core.sync_config_changed()?;
    assert!(core.track(id).pair.base.is_none() && core.track(id).pair.review.is_none());
    assert_eq!(core.sync_status(id).kind, GameTaskKind::Idle);
    let mut changed = core.track(id);
    changed.pair.pending = true;
    assert!(core.save_track(id, changed)?);
    core.sync = State::open(&core.db)?;
    core.save_config.target = saved.target;
    core.sync_config_changed()?;
    assert_eq!(core.track(id).pair.base, saved.pair.base);
    assert_eq!(core.track(id).pair.review, Some(Review::Compare));
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_reenable_keeps_pending_and_failed_association_stays_actionable() -> Result<()> {
    use crate::pages::SAVES;
    let temp = tempfile::tempdir()?;
    let (mut core, id) = actor(&temp)?;
    let mut prior = core.track(id);
    prior.pair.pending = true;
    assert!(core.save_track(id, prior.clone())?);
    core.game_action(&id.to_string(), GameAction::Saves)?;
    crate::pages::present_actor(&mut core, SAVES)?;
    let event = core
        .archives
        .events()
        .recv_timeout(Duration::from_secs(8))?;
    let outputs = core.archives.handle(&core.db, event)?;
    core.save_result(outputs)?;
    core.db.execute_batch("PRAGMA query_only=ON")?;
    core.sync_field(SAVES, id, "sync.mode", "1")?;
    assert!(core.sync_enabled(id));
    core.sync.details.entry(id).or_default().decision = Some(presentation::Decision::Separate);
    core.sync_field(SAVES, id, "sync.accept", "")?;
    assert!(core.sync.details[&id].decision.is_some());
    assert_eq!(core.track(id), prior);
    core.db.execute_batch("PRAGMA query_only=OFF")?;
    core.sync_back(SAVES, id)?;
    core.sync_field(SAVES, id, "sync.mode", "1")?;
    assert!(!core.sync_enabled(id));
    core.sync_field(SAVES, id, "sync.mode", "0")?;
    assert_eq!(core.track(id), prior);
    assert_eq!(core.sync.queue.pop_front(), Some((id, Kind::Upload, None)));
    assert!(core.sync.queue.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_unrecorded_exit_belongs_to_one_target() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut core, id) = actor(&temp)?;
    let a = core.save_config.target.clone();
    let mut b = a.clone().unwrap();
    b.parts.push("other".into());
    let mut previous = core.track(id);
    previous.pair.base = Some(wdeck_saves::sync::launch_base(
        Uuid::new_v4(),
        None,
        None,
        &Cancellation::default(),
    )?);
    assert!(core.save_track(id, previous.clone())?);
    for fail_b in [true, false] {
        core.db.execute_batch("PRAGMA query_only=ON")?;
        core.sync
            .launched
            .insert(id, core.save_config.target.clone().unwrap());
        core.sync_exit(id)?;
        assert!(core.missed_play(id));
        core.save_config.target = Some(b.clone());
        core.sync_config_changed()?;
        if !fail_b {
            core.db.execute_batch("PRAGMA query_only=OFF")?;
        }
        core.sync
            .launched
            .insert(id, core.save_config.target.clone().unwrap());
        core.sync_exit(id)?;
        assert_eq!(core.missed_play(id), fail_b);
        core.save_config.target = a.clone();
        core.sync_config_changed()?;
        assert!(core.missed_play(id));
        assert_eq!(core.track(id).pair.base, previous.pair.base);
        core.resume_sync(id, false);
        assert_eq!(core.sync.queue.front(), Some(&(id, Kind::Inspect, None)));
    }
    core.sync = State::open(&core.db)?;
    assert_eq!(core.track(id).pair.review, Some(Review::Compare));
    assert_eq!(core.track(id).pair.base, previous.pair.base);
    // Exercise the all-in-memory limit independently of the durable pairs.
    core.sync.tracks.clear();
    for n in 0..=PARKED_LIMIT {
        let target = RemotePath {
            parts: vec![n.to_string()],
            ..b.clone()
        };
        assert!(core.switch_updates(&Some(target.clone())).is_some());
        core.save_config.target = Some(target);
        core.remember_play(id);
        core.remember_play(id);
    }
    assert!(core.switch_updates(&Some(b.clone())).is_none());
    assert!(core.switch_updates(&core.save_config.target).is_some());
    assert_eq!(core.sync.unrecorded[&id].len(), PARKED_LIMIT + 1);
    core.forget_play(id);
    assert!(core.switch_updates(&Some(b)).is_some());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_resume_bulk_pending() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut core, _) = actor(&temp)?;
    let mut order = Vec::new();
    for count in [1000, 5000] {
        for i in order.len()..count {
            let id = Uuid::new_v4();
            let mut track = core.track(id);
            track.pair.pending = true;
            if i % 2 == 0 {
                track.pair.review = Some(Review::Compare);
            }
            core.sync.tracks.insert(id, track);
            order.push((i as i64, id));
        }
        core.sync.queue.clear();
        core.sync.details.clear();
        let start = Instant::now();
        core.resume_library(&order);
        let first = start.elapsed();
        let start = Instant::now();
        core.resume_library(&order);
        println!(
            "resume {count} pending first={first:?} repeat={:?}",
            start.elapsed()
        );
        assert_eq!(core.sync.queue.len(), count);
        assert_eq!(core.sync.queue.front().unwrap().1, Kind::Inspect);
        assert_eq!(core.sync.queue.back().unwrap().1, Kind::Upload);
    }
    core.sync.queue.clear();
    core.request_sync(order[0].1, Kind::Prefetch);
    core.request_sync(order[1].1, Kind::Manual);
    core.resume_library(&order[..2]);
    assert_eq!(core.sync.queue.len(), 2);
    assert_eq!(core.sync.queue[0], (order[1].1, Kind::Manual, None));
    assert_eq!(core.sync.queue[1], (order[0].1, Kind::Inspect, None));
    Ok(())
}

fn failed_local_exit(core: &mut Core, id: Uuid) -> Result<()> {
    let target = core.save_config.target.clone().unwrap();
    core.db.execute_batch("PRAGMA query_only=ON")?;
    core.sync.active.insert(
        id,
        Active {
            serial: 1,
            kind: Kind::Local,
            install: Some(core.games[0].install.clone()),
            target: target.clone(),
            login: None,
            stop: Cancellation::default(),
            started: Instant::now(),
            committing: false,
            denied: false,
            intent: None,
        },
    );
    core.finish_sync(id, Ok(Reply::Local(None, Some(true))))?;
    assert!(core.missed_play(id));
    core.sync.launched.insert(id, target);
    core.sync_exit(id)?;
    assert!(core.missed_play(id));
    core.db.execute_batch("PRAGMA query_only=OFF")?;
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_switch_reopens_before_any_job_at_new_target() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut core, id) = actor(&temp)?;
    let a = core.save_config.clone();
    assert!(a.store(&core.db)?);
    let mut b = a.clone();
    b.target.as_mut().unwrap().parts.push("other".into());
    let mut previous = core.track(id);
    previous.pair.base = Some(wdeck_saves::sync::launch_base(
        Uuid::new_v4(),
        None,
        None,
        &Cancellation::default(),
    )?);
    assert!(core.save_track(id, previous.clone())?);
    failed_local_exit(&mut core, id)?;
    assert!(core.save_sync_config(b.clone())?);
    core.sync = State::open(&core.db)?;
    core.save_config = crate::save_settings::load(&core.db)?;
    assert_eq!(core.save_config, b);
    assert!(core.save_sync_config(a)?);
    let restored = core.track(id);
    assert_eq!(restored.pair.base, previous.pair.base);
    assert!(restored.pair.pending);
    assert_eq!(restored.pair.review, Some(Review::Compare));
    core.resume_sync(id, false);
    assert_eq!(core.sync.queue.front(), Some(&(id, Kind::Inspect, None)));
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_switch_rolls_back_both_preferences_and_can_retry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (mut core, id) = actor(&temp)?;
    let a = core.save_config.clone();
    assert!(a.store(&core.db)?);
    let mut b = a.clone();
    b.target.as_mut().unwrap().revision += 1;
    failed_local_exit(&mut core, id)?;
    let other = Uuid::new_v4();
    core.remember_play(other);
    for trigger in [
        "BEFORE INSERT ON preferences WHEN NEW.name GLOB 'player_sync.*' BEGIN SELECT RAISE(IGNORE); END;",
        "BEFORE INSERT ON preferences WHEN NEW.name='save_sync' BEGIN SELECT RAISE(IGNORE); END;",
        "AFTER UPDATE ON preferences WHEN NEW.name='save_sync' BEGIN DELETE FROM preferences WHERE name GLOB 'player_sync.*'; END;",
    ] {
        core.db.execute_batch(&format!("CREATE TRIGGER skip {trigger}"))?;
        assert!(!core.save_sync_config(b.clone())?);
        assert_eq!(core.save_config, a);
        assert_eq!(crate::save_settings::load(&core.db)?, a);
        assert!(State::open(&core.db)?.tracks.is_empty());
        assert!(core.missed_play(id) && core.missed_play(other));
        assert!(core.sync.details[&id].retry.is_some());
        core.db.execute_batch("DROP TRIGGER skip")?;
    }
    assert!(core.save_sync_config(b)?);
    assert!(core.sync.unrecorded.is_empty());
    let restored = State::open(&core.db)?;
    for game in [id, other] {
        assert_eq!(
            restored.tracks[&game].pair_at(&a.target).unwrap().review,
            Some(Review::Compare)
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_sync_switch_reserves_union_and_reuses_a_parked_slot() -> Result<()> {
    for (pending, missed) in [(true, false), (false, true), (true, true)] {
        let temp = tempfile::tempdir()?;
        let (mut core, id) = actor(&temp)?;
        let a = core.save_config.clone();
        assert!(a.store(&core.db)?);
        let mut b = a.clone();
        b.target.as_mut().unwrap().parts.push("other".into());
        let mut full = core.track(id);
        full.pair.pending = pending;
        full.parked = (0..PARKED_LIMIT)
            .map(|n| {
                (
                    RemotePath {
                        parts: vec![n.to_string()],
                        ..a.target.clone().unwrap()
                    },
                    Pair {
                        pending: true,
                        ..Pair::default()
                    },
                )
            })
            .collect();
        assert!(core.save_track(id, full.clone())?);
        if missed {
            failed_local_exit(&mut core, id)?;
        }
        let before = core.db.total_changes();
        assert!(!core.save_sync_config(b.clone())?);
        assert_eq!(core.db.total_changes(), before);
        assert_eq!(core.save_config, a);
        assert_eq!(core.track(id), full);
        assert_eq!(core.missed_play(id), missed);
        let mut existing = a.clone();
        existing.target = Some(full.parked[0].0.clone());
        assert!(core.save_sync_config(existing)?);
        let mut active = core.track(id);
        assert_eq!(active.parked.len(), PARKED_LIMIT);
        assert!(active.pair.pending);
        active.pair.pending = false;
        assert!(core.save_track(id, active)?);
        assert!(core.save_sync_config(b)?);
        core.sync = State::open(&core.db)?;
        assert!(core.save_sync_config(a)?);
        assert!(core.track(id).pair.pending);
        assert_eq!(core.track(id).pair.review.is_some(), missed);
    }
    Ok(())
}
