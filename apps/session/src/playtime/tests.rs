use super::*;
use crate::focus::{Layer, Scene};
use wdeck_platform::{WindowInfo, WindowKind};
use wdeck_protocol::Role;

fn memory() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    install_schema(&db).unwrap();
    db
}

fn record(id: Uuid) -> Record {
    Record {
        install: wdeck_workflow::Installation {
            id,
            name: "Legacy game".into(),
            native_id: None,
            developer: String::new(),
            root: "/unused".into(),
            origin: None,
            entry: "run".into(),
            runner: wdeck_protocol::Runner::Native,
            art: Default::default(),
            vndb_work: None,
            vndb_release: None,
            category: "OTHER".into(),
            details: Default::default(),
            managed: None,
            position_version: 0,
        },
        steam: None,
        options: Default::default(),
        title_override: false,
        art_overrides: 0,
        favorite: false,
        hidden: false,
        last_played: 0,
        added: 7,
        available: true,
    }
}

#[test]
fn switching_excludes_pauses_and_keeps_fractions_across_checkpoints() {
    let db = memory();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mut clock = Clock::default();
    let start = Instant::now();
    let t = |seconds| start + Duration::from_secs(seconds);
    let fraction = Duration::from_nanos(570);
    clock.observe(&db, Some(a), start);
    clock.observe(&db, Some(a), t(1));
    clock.observe(&db, None, t(4) + fraction);
    clock.observe(&db, Some(b), t(11));
    clock.observe(&db, Some(a), t(25));
    clock.checkpoint(&db, t(59));
    assert_eq!(
        Clock::default().total(&db, a, t(60)).unwrap(),
        Duration::ZERO
    );
    let total = Duration::from_secs(39) + fraction;
    for _ in 0..5 {
        assert_eq!(clock.total(&db, a, t(60)).unwrap(), total);
    }
    assert_eq!(clock.run_elapsed(a, t(60)), Some(total));
    clock.checkpoint(&db, t(60));
    assert_eq!(clock.total(&db, a, t(60)).unwrap(), total);
    assert_eq!(clock.run_elapsed(a, t(60)), Some(total));
    clock.observe(&db, Some(b), t(60) + fraction);
    assert_eq!(clock.run_elapsed(a, t(61)), Some(total + fraction));
    clock.closed(&db, &a.to_string(), t(61));
    assert_eq!(clock.active.unwrap().owner, b);
    clock.closed(&db, &b.to_string(), t(70) + fraction);
    clock.finish(&db, t(1000));
    clock.finish(&db, t(2000));
    let reopened = Clock::default();
    assert_eq!(reopened.total(&db, a, t(2000)).unwrap(), total + fraction);
    assert_eq!(
        reopened.total(&db, b, t(2000)).unwrap(),
        Duration::from_secs(24)
    );
}

#[test]
fn seat_loss_excludes_inactive_time_and_preserves_the_saved_frontier() {
    let db = memory();
    let first = Uuid::new_v4();
    let next = Uuid::new_v4();
    let base = Instant::now() - Duration::from_secs(200);
    let t = |seconds| base + Duration::from_secs(seconds);
    let mut clock = Clock::default();
    clock.observe(&db, Some(first), t(0));
    clock.checkpoint(&db, t(60));
    // A delayed seat event can be older than a completed database checkpoint.
    clock.pause_for_seat(&db, t(55));
    assert_eq!(
        clock.run_elapsed(first, t(90)),
        Some(Duration::from_secs(60))
    );
    assert_eq!(
        clock.total(&db, first, t(90)).unwrap(),
        Duration::from_secs(60)
    );
    clock.observe(&db, Some(first), t(90));
    clock.pause_for_seat(&db, t(95));
    clock.observe(&db, Some(next), t(130));
    clock.pause_for_seat(&db, t(145));
    clock.finish(&db, t(155));
    assert_eq!(
        clock.total(&db, first, t(155)).unwrap(),
        Duration::from_secs(65)
    );
    assert_eq!(
        clock.total(&db, next, t(155)).unwrap(),
        Duration::from_secs(15)
    );
}

#[test]
fn failed_transaction_is_retried_once_without_duplicates() {
    let db = memory();
    db.execute_batch(
        "CREATE TRIGGER busy BEFORE INSERT ON local_playtime
       WHEN EXISTS(SELECT 1 FROM local_playtime) BEGIN SELECT RAISE(ABORT, 'busy'); END;",
    )
    .unwrap();
    let mut clock = Clock::default();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let start = Instant::now();
    let t = |seconds| start + Duration::from_secs(seconds);
    clock.observe(&db, Some(a), start);
    clock.observe(&db, Some(b), t(14));
    clock.checkpoint(&db, t(60));
    assert!(clock.failed);
    assert_eq!(clock.pending.len(), 1);
    assert_eq!(clock.active.unwrap().owner, b);
    assert_eq!(clock.active.unwrap().unpersisted_since, t(14));
    assert_eq!(clock.run_elapsed(a, t(60)), Some(Duration::from_secs(14)));
    assert_eq!(clock.run_elapsed(b, t(60)), Some(Duration::from_secs(46)));
    assert_eq!(
        db.query_row("SELECT count(*) FROM local_playtime", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER busy").unwrap();
    clock.closed(&db, &b.to_string(), t(70));
    assert_eq!(clock.run_elapsed(b, t(70)), None);
    clock.checkpoint(&db, t(119));
    assert!(clock.failed);
    clock.checkpoint(&db, t(120));
    assert!(!clock.failed);
    assert!(clock.pending.is_empty() && clock.due.is_none());
    assert_eq!(clock.run_elapsed(a, t(140)), Some(Duration::from_secs(14)));
    assert_eq!(
        clock.total(&db, a, t(140)).unwrap(),
        Duration::from_secs(14)
    );
    assert_eq!(
        clock.total(&db, b, t(140)).unwrap(),
        Duration::from_secs(56)
    );
}

#[test]
fn sidebar_uses_the_confirmed_base_run_for_both_hosts() {
    let db = memory();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mut clock = Clock::default();
    let start = Instant::now();
    let t = |seconds| start + Duration::from_secs(seconds);
    clock.observe(&db, Some(a), t(0));
    clock.observe(&db, None, t(63));
    clock.observe(&db, Some(b), t(120));
    clock.observe(&db, None, t(243));

    let game = Scene {
        base: Target {
            task: a.to_string(),
            role: None,
            window: 501,
            app_id: 0,
        },
        layer: None,
    };
    let mut focus = Focus::default();
    focus.confirmed = true;
    focus.current = Some(game.clone());
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), None);
    focus.current.as_mut().unwrap().layer = Some(Layer::new(Role::Shell, 700, false));
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), Some(1));
    focus.confirmed = false;
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), None);
    focus.confirmed = true;

    let mut switcher = game;
    switcher.layer = Some(Layer::new(Role::Switcher, 701, false));
    focus.current = Some(switcher.clone());
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), None);
    focus.current = switcher.with_sidebar(true);
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), Some(1));
    let nested = focus.current.as_mut().unwrap();
    nested.base = Target {
        task: b.to_string(),
        role: None,
        window: 502,
        app_id: 0,
    };
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), Some(2));

    let scene = focus.current.as_mut().unwrap();
    let base = scene.base.clone();
    scene.base = Target::ui(Role::Home, 100, "home".into());
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), None);
    focus.current.as_mut().unwrap().base.task = "window:502".into();
    focus.current.as_mut().unwrap().base.role = None;
    assert_eq!(clock.sidebar_minutes(&focus, t(350)), None);
    focus.current.as_mut().unwrap().base = base;

    clock.closed(&db, &b.to_string(), t(351));
    assert_eq!(clock.sidebar_minutes(&focus, t(351)), None);
    clock.observe(&db, Some(b), t(420));
    clock.observe(&db, None, t(438));
    assert_eq!(clock.sidebar_minutes(&focus, t(500)), Some(0));
    assert_eq!(
        clock.total(&db, b, t(500)).unwrap(),
        Duration::from_secs(141)
    );
}

#[test]
fn detail_is_read_only_handles_long_times_and_old_v5_reopens() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("db.sqlite");
    let id = Uuid::new_v4();
    {
        let db = Connection::open(&path)?;
        crate::db::configure(&db)?;
        let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let mut clock = Clock::default();
        let field = clock.field(&db, id);
        assert_eq!(field.value, "暂无记录");
        assert!(field.disabled);
        assert_eq!(display(Duration::from_nanos(1)), "不到 1 分钟");
        assert_eq!(display(Duration::from_secs(120)), "2 分钟");
        assert_eq!(display(Duration::from_secs(3600)), "1 小时");
        let start = Instant::now();
        clock.observe(&db, Some(id), start);
        clock.finish(&db, start + Duration::from_secs(3600 * 1550 + 500));
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))?,
            version
        );
    }
    let db = Connection::open(&path)?;
    crate::db::configure(&db)?;
    let clock = Clock::default();
    assert_eq!(clock.field(&db, id).value, "1550 小时 8 分钟");
    assert_eq!(clock.field(&db, Uuid::new_v4()).value, "暂无记录");
    db.execute_batch("DROP TABLE local_playtime")?;
    assert_eq!(clock.field(&db, id).value, "暂时无法读取");
    Ok(())
}

#[test]
fn passive_notifications_keep_time_only_for_the_verified_main_window() {
    let (tx, _rx) = crossbeam_channel::bounded(1);
    let ui = Clients::new(tx);
    let mut tasks = Tasks::default();
    let mut clock = Clock::default();
    let id = Uuid::new_v4();
    let game = record(id);
    let foreground = Some(Foreground::Game(id));
    let mut focus = Focus::default();
    focus.epoch = 11;
    focus.current = Some(Scene {
        base: Target {
            task: id.to_string(),
            role: None,
            window: 501,
            app_id: 0,
        },
        layer: None,
    });
    assert!(candidate(&focus, false).is_none());
    focus.confirmed = true;
    let verify = |f: &Focus, c: &mut Clock, t: &Tasks, games: &[Record]| {
        candidate(f, false).and_then(|target| c.verify(&ui, t, games, f.epoch, target))
    };
    let active = |f: &Focus, c: &mut Clock, t: &Tasks| verify(f, c, t, std::slice::from_ref(&game));
    assert!(active(&focus, &mut clock, &tasks).is_none());
    clock.recheck();
    tasks.windows.push(WindowInfo {
        window: 501,
        pid: 12,
        lifetime: 0,
        pid_verified: true,
        start_time: Some(48),
        transient_for: None,
        kind: WindowKind::Normal,
        override_redirect: false,
        modal: false,
        app_id: 0,
        class: String::new(),
        title: String::new(),
        mapped: true,
        overlay: false,
        supports_delete: true,
    });
    assert!(active(&focus, &mut clock, &tasks).is_none());
    clock.recheck();
    tasks.groups.insert(
        id.to_string(),
        vec![wdeck_launcher::ProcessIdentity {
            pid: 12,
            start_ticks: 48,
        }],
    );
    assert_eq!(active(&focus, &mut clock, &tasks), foreground);
    assert_eq!(clock.entered(foreground), Some(id));
    assert!(candidate(&focus, true).is_none());
    for (host, passive) in [
        (Role::Shell, true),
        (Role::Shell, false),
        (Role::Switcher, false),
    ] {
        focus.current.as_mut().unwrap().layer = Some(Layer::new(host, 7, passive));
        let observed = active(&focus, &mut clock, &tasks);
        assert_eq!(observed, foreground.filter(|_| passive));
        assert!(clock.entered(observed).is_none());
    }
    focus.current.as_mut().unwrap().layer = None;
    tasks.windows[0].kind = WindowKind::Dialog;
    clock.recheck();
    let observed = active(&focus, &mut clock, &tasks);
    assert!(observed.is_none());
    assert!(clock.entered(observed).is_none());
    tasks.windows[0].kind = WindowKind::Normal;
    assert_eq!(active(&focus, &mut clock, &tasks), None); // cached rejection
    clock.recheck();
    assert_eq!(active(&focus, &mut clock, &tasks), foreground);
    assert!(clock.entered(foreground).is_none());
    clock.recheck();
    assert_eq!(
        verify(&focus, &mut clock, &tasks, &[]),
        Some(Foreground::Other)
    );
    tasks.windows[0].kind = WindowKind::ImplicitNormal;
    clock.recheck();
    assert!(verify(&focus, &mut clock, &tasks, &[]).is_none());
    clock.recheck();
    assert_eq!(active(&focus, &mut clock, &tasks), foreground);
    let mut record = game.clone();
    record.steam = Some("42".into());
    clock.recheck();
    assert!(verify(&focus, &mut clock, &tasks, std::slice::from_ref(&record)).is_none());

    record.steam = None;
    tasks.windows[0].start_time = Some(75);
    clock.recheck();
    assert!(verify(&focus, &mut clock, &tasks, &[record]).is_none());
    focus.epoch += 1;
    focus.current.as_mut().unwrap().base.task = "steam".into();
    assert!(active(&focus, &mut clock, &tasks).is_none());
}

#[test]
fn confirmed_handoffs_update_recency_and_closing_ends_a_run() {
    let db = memory();
    let mut clock = Clock::default();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let game = |id| Some(Foreground::Game(id));
    assert_eq!(clock.entered(game(a)), Some(a));
    assert_eq!(clock.entered(None), None);
    assert_eq!(clock.entered(game(a)), None);
    assert_eq!(clock.entered(game(b)), Some(b));
    assert_eq!(clock.entered(game(a)), Some(a));
    assert_eq!(clock.entered(Some(Foreground::Other)), None);
    assert_eq!(clock.entered(game(a)), Some(a));
    clock.closed(&db, &b.to_string(), Instant::now());
    assert_eq!(clock.entered(game(a)), None);
    clock.closed(&db, &a.to_string(), Instant::now());
    assert_eq!(clock.entered(game(a)), Some(a));
    assert_eq!(db::access_time(100, 100), 101);
    assert_eq!(db::access_time(100, 101), 102);
    assert_eq!(db::access_time(100, 2000), 2001);
}

fn confirm(focus: &mut Focus, base: Target, layer: Option<Layer>) {
    focus.request(Scene { base, layer });
    commit(focus);
}

fn commit(focus: &mut Focus) {
    focus.commands();
    let window = focus.target.as_ref().unwrap().owner().window;
    focus.ack_window(focus.compositor, window).unwrap();
    let generation = focus.output_ready(focus.epoch).unwrap();
    focus.commit(generation).unwrap();
}

fn applications() -> (Tasks, Clients) {
    let mut tasks = Tasks::default();
    for (index, task) in ["app:viewer.desktop", "app:editor.desktop", "steam"]
        .into_iter()
        .enumerate()
    {
        let mut w = crate::tasks::tests::window();
        w.window += index as u32;
        w.pid += index as u32;
        if task == "steam" {
            w.app_id = 769;
            tasks.steam_ready = true;
        }
        tasks.bind(task, (w.app_id != 0).then_some(w.app_id));
        tasks.groups.insert(
            task.into(),
            vec![wdeck_launcher::ProcessIdentity {
                pid: w.pid,
                start_ticks: w.start_time.unwrap(),
            }],
        );
        tasks.windows.push(w);
    }
    (tasks, Clients::new(crossbeam_channel::bounded(1).0))
}

#[track_caller]
fn expect_visit(
    clock: &mut Clock,
    focus: &Focus,
    ui: &Clients,
    tasks: &Tasks,
    expected: Option<&str>,
) {
    let owner = candidate(focus, false);
    let verified = owner.and_then(|t| clock.verify(ui, tasks, &[], focus.epoch, t));
    assert_eq!(
        clock.entered_application(focus, owner, verified).as_deref(),
        expected
    );
}

#[test]
fn desktop_visits_require_a_verified_main_window_and_a_real_handoff() {
    let (mut tasks, ui) = applications();
    let viewer = tasks.target("app:viewer.desktop", |_| false).unwrap();
    let editor = tasks.target("app:editor.desktop", |_| false).unwrap();
    let mut clock = Clock::default();
    let mut focus = Focus::default();
    focus.request(Scene {
        base: viewer.clone(),
        layer: None,
    });
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    commit(&mut focus);
    for kind in [
        WindowKind::Menu,
        WindowKind::Dialog,
        WindowKind::Tooltip,
        WindowKind::ImplicitNormal,
    ] {
        tasks.windows[0].kind = kind;
        clock.recheck();
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
    }
    tasks.windows[0].kind = WindowKind::Normal;
    tasks.windows[0].start_time = Some(49);
    clock.recheck();
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    tasks.windows[0].start_time = Some(48);
    clock.recheck();
    expect_visit(&mut clock, &focus, &ui, &tasks, Some("viewer.desktop"));
    for _ in 0..1024 {
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
    }
    focus.suspend_for_menu();
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    for (role, passive) in [
        (Role::Shell, false),
        (Role::Shell, true),
        (Role::Switcher, false),
    ] {
        confirm(
            &mut focus,
            viewer.clone(),
            Some(Layer::new(role, 705, passive)),
        );
        clock.recheck();
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
    }
    // Crossing a different preview under the switcher does not visit it.
    confirm(
        &mut focus,
        editor.clone(),
        Some(Layer::new(Role::Switcher, 705, false)),
    );
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    confirm(&mut focus, viewer.clone(), None);
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    confirm(&mut focus, editor.clone(), None);
    expect_visit(&mut clock, &focus, &ui, &tasks, Some("editor.desktop"));
    confirm(&mut focus, viewer.clone(), None);
    expect_visit(&mut clock, &focus, &ui, &tasks, Some("viewer.desktop"));
    // Management instances also have app: keys, but never appear as desktop IDs.
    let settings = Role::App(wdeck_protocol::ManagementKind::Settings);
    confirm(
        &mut focus,
        Target::ui(settings, 800, format!("app:{}", Uuid::new_v4())),
        None,
    );
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    confirm(&mut focus, viewer.clone(), None);
    expect_visit(&mut clock, &focus, &ui, &tasks, Some("viewer.desktop"));
    let db = memory();
    clock.closed(&db, &editor.task, Instant::now());
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    clock.closed(&db, &viewer.task, Instant::now());
    confirm(&mut focus, viewer, None);
    expect_visit(&mut clock, &focus, &ui, &tasks, Some("viewer.desktop"));
}

#[test]
fn game_prompt_never_visits_steam_or_consumes_a_later_client_switch() {
    let (mut tasks, ui) = applications();
    let steam = tasks.target("steam", |_| false).unwrap();
    let home = Target::ui(Role::Home, 800, "home".into());
    let mut clock = Clock::default();
    let mut focus = Focus::default();
    for kind in [WindowKind::Normal, WindowKind::Dialog] {
        confirm(&mut focus, home.clone(), None);
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
        tasks.windows[2].kind = kind;
        clock.steam_launch_prompt();
        focus.request(Scene {
            base: steam.clone(),
            layer: None,
        });
        // The last committed scene remains Home until the handoff succeeds.
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
        commit(&mut focus);
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
        // The game request can end while the client remains on screen.
        clock.closed(&memory(), &Uuid::new_v4().to_string(), Instant::now());
        tasks.windows[2].kind = WindowKind::Normal;
        clock.recheck();
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
        confirm(
            &mut focus,
            steam.clone(),
            Some(Layer::new(Role::Shell, 701, false)),
        );
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
        confirm(&mut focus, steam.clone(), None);
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
        confirm(&mut focus, home.clone(), None);
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
        confirm(&mut focus, steam.clone(), None);
        expect_visit(&mut clock, &focus, &ui, &tasks, Some(STEAM_APP_ID));
        expect_visit(&mut clock, &focus, &ui, &tasks, None);
    }
    confirm(&mut focus, home.clone(), None);
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    clock.steam_launch_prompt();
    focus.request(Scene {
        base: steam.clone(),
        layer: None,
    });
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    confirm(
        &mut focus,
        home,
        Some(Layer::new(Role::Switcher, 701, false)),
    );
    expect_visit(&mut clock, &focus, &ui, &tasks, None);
    confirm(&mut focus, steam, None);
    expect_visit(&mut clock, &focus, &ui, &tasks, Some(STEAM_APP_ID));
}

#[test]
fn game_visit_retries_without_losing_newer_record_fields() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("visit.sqlite");
    let db = Connection::open(&path)?;
    db::configure(&db)?;
    let id = Uuid::new_v4();
    let fresh = record(id);
    db::save(&db, &fresh)?;
    db.execute(
        "UPDATE library SET record=json_remove(record, '$.last_played') WHERE id=?1",
        [fresh.id()],
    )?;
    let stale = db::get(&db, &fresh.id())?.unwrap();
    assert_eq!(stale.last_played, 0);
    assert_eq!(stale.added, 7);

    let mut clock = Clock::default();
    let rival = Connection::open(&path)?;
    rival.execute_batch("BEGIN IMMEDIATE")?;
    clock.queue_visit(id, 20);
    assert!(clock.write_visits(&db).is_empty());
    assert!(clock.visit_write_failed);
    assert_eq!(db::get(&db, &fresh.id())?.unwrap().last_played, 0);
    clock.queue_visit(id, 30);
    clock.queue_visit(id, 25);
    rival.execute(
        "UPDATE library SET record=json_set(record, '$.favorite', json('true')) WHERE id=?1",
        [fresh.id()],
    )?;
    rival.execute_batch("COMMIT")?;
    assert_eq!(clock.write_visits(&db), [(id, 30)]);
    assert!(clock.write_visits(&db).is_empty());
    let updated = db::get(&db, &fresh.id())?.unwrap();
    assert!(updated.favorite);
    assert_eq!(updated.last_played, 30);
    assert_eq!(updated.added, stale.added);

    let mut stale_edit = stale;
    stale_edit.install.name = "Edited".into();
    db::save(&db, &stale_edit)?;
    let updated = db::get(&db, &fresh.id())?.unwrap();
    assert_eq!(updated.last_played, 30);
    assert_eq!(updated.install.name, "Edited");
    assert!(db::record_visits(&db, [(Uuid::nil(), 40)])?.is_empty());
    Ok(())
}

#[test]
fn full_batch_with_an_active_game_retries_without_waiting_for_a_busy_writer() -> anyhow::Result<()>
{
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("busy.sqlite");
    let db = Connection::open(&path)?;
    crate::db::configure(&db)?;
    let rival = Connection::open(&path)?;
    rival.execute_batch("BEGIN IMMEDIATE")?;
    let mut clock = Clock::default();
    for _ in 0..MAX_PENDING {
        clock
            .pending
            .insert(Uuid::new_v4(), Duration::from_secs(1234));
    }
    let id = Uuid::new_v4();
    let start = Instant::now();
    clock.observe(&db, Some(id), start);
    db.busy_timeout(Duration::from_secs(2))?;
    let before = Instant::now();
    clock.checkpoint(&db, start + INTERVAL);
    assert!(before.elapsed() < Duration::from_secs(1));
    assert_eq!(
        db.pragma_query_value(None, "busy_timeout", |r| r.get::<_, i64>(0))?,
        2000
    );
    assert!(clock.failed);
    assert_eq!(clock.pending.len(), MAX_PENDING);
    assert_eq!(clock.active.unwrap().owner, id);
    assert_eq!(clock.active.unwrap().unpersisted_since, start);
    rival.execute_batch("ROLLBACK")?;
    clock.checkpoint(&db, start + INTERVAL * 2);
    assert!(!clock.failed);
    assert!(clock.pending.is_empty());
    assert_eq!(clock.total(&db, id, start + INTERVAL * 2)?, INTERVAL * 2);
    assert_eq!(
        clock.run_elapsed(id, start + INTERVAL * 2),
        Some(INTERVAL * 2)
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM local_playtime", [], |r| r
            .get::<_, i64>(0))?,
        MAX_PENDING as i64 + 1
    );
    clock.finish(&db, start + INTERVAL * 2);
    assert_eq!(
        Clock::default().total(&db, id, start + INTERVAL * 3)?,
        INTERVAL * 2
    );
    Ok(())
}

#[test]
fn explicit_sleep_and_keyboard_teardown_stop_playtime() {
    let now = Instant::now();
    let mut idle = crate::idle::State::default();
    let mut keyboard = crate::osk::Keyboard::default();
    assert!(!covered_by_system(&idle, &keyboard, now));
    idle.begin_explicit_sleep();
    assert!(covered_by_system(&idle, &keyboard, now));
    idle.finish_explicit_sleep(false);
    assert!(!covered_by_system(&idle, &keyboard, now));
    keyboard.exit = Some(crossbeam_channel::never());
    assert!(covered_by_system(&idle, &keyboard, now));
}
