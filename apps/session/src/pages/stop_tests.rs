//! Exercise Home confirmation without giving the runtime a termination request.
use super::*;
use crate::{
    focus::{Scene, Target},
    run::Start,
    tasks::BackgroundExit,
};
use uuid::Uuid;
use wdeck_launcher::ProcessIdentity;

fn stop_offer(core: &mut Core, game: &str, run: Uuid) -> Result<u64> {
    core.game_action(game, GameAction::Stop)?;
    assert_eq!(
        core.pages.view(Role::Home),
        Some(View::BackgroundExit(game.into(), BackgroundExit::Game(run)))
    );
    let page = &core.pages.permits[&Role::Home].wire;
    assert!(page.accepts(page.revision, "task.cancel", ""));
    assert!(page.accepts(page.revision, "task.confirm", ""));
    Ok(page.revision)
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_authorizes_only_the_current_run_and_waits_for_thaw() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let (sender, requests) = crossbeam_channel::unbounded();
    core.run.requests = sender;
    let game = super::disk_tests::publish(&mut core)?.id();
    let home = Role::Home;
    core.focus.current = Some(Scene {
        base: Target::ui(home, 1, "home".into()),
        layer: None,
    });
    core.focus.confirmed = true;

    let first = Uuid::new_v4();
    core.tasks.stoppable.insert(game.clone(), first);
    core.tasks.groups.insert(
        game.clone(),
        vec![ProcessIdentity {
            pid: 101,
            start_ticks: 20,
        }],
    );
    let steam = vec![ProcessIdentity {
        pid: 102,
        start_ticks: 21,
    }];
    core.tasks.steam_ready = true;
    core.tasks.groups.insert("steam".into(), steam.clone());
    core.fixture_paused_game(&game, first);

    let cancelled = stop_offer(&mut core, &game, first)?;
    core.field(home, cancelled, "task.cancel", String::new())?;
    assert!(core.pages.view(home).is_none());
    assert!(core.pause.paused(&game));
    assert!(!core.pause.awaiting_close(&game));
    assert!(requests.is_empty());

    let previous = stop_offer(&mut core, &game, first)?;
    assert_ne!(previous, cancelled);
    core.field(home, cancelled, "task.confirm", String::new())?;
    assert_eq!(core.pages.permits[&home].wire.revision, previous);
    assert!(!core.pause.awaiting_close(&game));
    assert!(requests.is_empty());

    // A current page can still identify a run which has since exited.
    let current = Uuid::new_v4();
    core.tasks.stoppable.insert(game.clone(), current);
    core.tasks.groups.get_mut(&game).unwrap()[0].start_ticks += 5;
    core.fixture_paused_game(&game, current);
    core.field(home, previous, "task.confirm", String::new())?;
    assert!(core.pages.view(home).is_none());
    assert!(core.pause.paused(&game));
    assert!(!core.pause.awaiting_close(&game));
    assert!(requests.is_empty());

    let revision = stop_offer(&mut core, &game, current)?;
    core.field(home, revision, "task.confirm", String::new())?;
    assert!(core.pages.view(home).is_none());
    assert!(core.pause.awaiting_close(&game));
    assert!(!core.pause.awake(&game));
    assert!(requests.is_empty());
    core.field(home, revision, "task.confirm", String::new())?;
    core.fixture_thaw_reply(&game, false)?;
    assert!(core.pause.awaiting_close(&game));
    assert!(requests.is_empty());

    core.fixture_thaw_reply(&game, true)?;
    assert!(matches!(
        requests.try_recv()?,
        Start::Terminate { task, run, steam: None, .. } if task == game && run == current
    ));
    assert!(core.activity.closing(&game));
    assert!(!core.pause.awaiting_close(&game));
    core.fixture_thaw_reply(&game, true)?;
    core.field(home, revision, "task.confirm", String::new())?;
    assert!(requests.is_empty());

    assert_eq!(
        core.background_exit("steam"),
        Some(BackgroundExit::Steam(steam))
    );
    core.confirm_background_exit(home, "steam")?;
    let revision = core.pages.permits[&home].wire.revision;
    core.field(home, revision, "task.confirm", String::new())?;
    assert!(matches!(
        requests.try_recv()?,
        Start::ShutdownSteam {
            busy: false,
            restart: None
        }
    ));
    assert!(requests.is_empty());
    Ok(())
}
