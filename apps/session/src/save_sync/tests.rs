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
    let (grant, reply) = bounded(1);
    core.sync_message(Message::Commit(serial, grant))?;
    assert_ne!(reply.try_recv(), Ok(true));
    core.game_action(&game.id(), GameAction::Play)?;
    let restarted = core.sync.active[&id].serial;
    assert_ne!(serial, restarted);
    core.games[0].install.position_version += 1;
    let (grant, reply) = bounded(1);
    core.sync_message(Message::Commit(restarted, grant))?;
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
    assert!(launched.is_empty() && core.sync.launched.contains(&id));
    Ok(())
}
