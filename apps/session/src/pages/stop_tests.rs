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

    core.tasks.stoppable.remove(&game);
    core.game_action(&game, GameAction::Menu)?;
    let initial = core.pages.permits[&home].wire.revision;
    assert!(core.pages.permits[&home].wire.field("stop").is_none());
    core.runtime(crate::run::Update::StopOffer(game.clone(), Some(first)))?;
    let stopping = core.pages.permits[&home].wire.revision;
    assert_ne!(stopping, initial);
    assert!(core.pages.permits[&home].wire.field("stop").is_some());
    core.runtime(crate::run::Update::StopOffer(game.clone(), Some(first)))?;
    core.runtime(crate::run::Update::StopOffer("unrelated".into(), None))?;
    assert_eq!(core.pages.permits[&home].wire.revision, stopping);
    core.runtime(crate::run::Update::StopOffer(game.clone(), None))?;
    assert!(core.pages.permits[&home].wire.field("stop").is_none());
    core.field(home, stopping, "stop", String::new())?;
    assert_eq!(core.pages.view(home), Some(View::GameMenu(game.clone())));
    core.runtime(crate::run::Update::StopOffer(game.clone(), Some(first)))?;
    let menu = &core.pages.permits[&home].wire;
    assert!(menu.field("stop").is_some_and(|field| field.danger));
    core.field(home, menu.revision, "stop", String::new())?;
    assert_eq!(
        core.pages.view(home),
        Some(View::BackgroundExit(
            game.clone(),
            BackgroundExit::Game(first)
        ))
    );
    let cancelled = core.pages.permits[&home].wire.revision;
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
            restart: None,
            switch: None,
        }
    ));
    assert!(requests.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_switch_withdraws_queued_permission_and_requires_player_settled() -> Result<()> {
    use crate::{
        run::Update,
        switch_tasks::{Permit, Progress},
    };
    use wdeck_launcher::EndDelivery;

    fn advance(core: &mut Core) -> Result<Progress> {
        core.fixture_switch_check_due();
        core.advance_switch_close()
    }

    fn preflight(core: &mut Core, requests: &crossbeam_channel::Receiver<Start>) -> Result<Permit> {
        assert!(matches!(advance(core)?, Progress::Working { .. }));
        let Start::SwitchProbe {
            permit: Some(permit),
            reply,
            ..
        } = requests.try_recv()?
        else {
            anyhow::bail!("missing fresh activity check");
        };
        reply.send(Ok(()))?;
        assert!(matches!(advance(core)?, Progress::Working { .. }));
        Ok(permit)
    }

    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let (sender, requests) = crossbeam_channel::unbounded();
    core.run.requests = sender;
    let game = super::disk_tests::publish(&mut core)?.id();
    core.focus.current = Some(Scene {
        base: Target::ui(Role::Home, 1, "home".into()),
        layer: None,
    });
    core.focus.confirmed = true;

    let process = ProcessIdentity {
        pid: 105,
        start_ticks: 44,
    };
    let run = Uuid::new_v4();
    core.tasks.stoppable.insert(game.clone(), run);
    core.tasks.local_runs.insert(game.clone(), run);
    core.tasks.groups.insert(game.clone(), vec![process]);
    core.fixture_paused_game(&game, run);
    let ordinary = "app:browser.desktop";
    core.tasks.groups.insert(
        ordinary.into(),
        vec![ProcessIdentity {
            pid: 106,
            start_ticks: 45,
        }],
    );

    let plan = core.switch_plan();
    assert!(plan.blockers.is_empty());
    assert_eq!(
        plan.entries.len(),
        1,
        "the background game is required and the browser is retained"
    );
    assert!(matches!(plan.entries[0].action, TaskClose::EndGame { .. }));
    core.start_switch_close(plan.clone())?;
    let queued = preflight(&mut core, &requests)?;
    assert!(matches!(advance(&mut core)?, Progress::Working { .. }));
    assert!(requests.is_empty(), "no stop is queued before thaw");
    core.cancel_switch_close("fixture cancellation");
    assert!(!queued.current());
    core.fixture_thaw_reply(&game, true)?;
    assert!(
        requests.is_empty(),
        "the old thaw acknowledgement cannot send a stop"
    );
    assert!(matches!(advance(&mut core)?, Progress::Failed { .. }));

    for delivered in [EndDelivery::Partial, EndDelivery::Complete] {
        core.start_switch_close(plan.clone())?;
        let _ = preflight(&mut core, &requests)?;
        assert!(matches!(advance(&mut core)?, Progress::Working { .. }));
        let Start::Terminate {
            task,
            run: delivered_run,
            deadline,
            permit: Some(permit),
            ..
        } = requests.try_recv()?
        else {
            anyhow::bail!("missing permitted stop request");
        };
        assert_eq!(task, game);
        assert_eq!(delivered_run, run);
        assert!(permit.current());
        core.runtime(Update::EndResult {
            task: game.clone(),
            run,
            deadline,
            result: Ok(delivered),
        })?;
        if delivered == EndDelivery::Partial {
            assert!(
                matches!(advance(&mut core)?, Progress::Failed { completed, .. } if completed.is_empty())
            );
            assert!(!permit.current());
            assert!(requests.is_empty());
        }
    }
    assert!(
        matches!(advance(&mut core)?, Progress::Working { .. }),
        "delivery alone cannot complete"
    );
    core.runtime(Update::LocalExited {
        task: game.clone(),
        run,
    })?;
    core.runtime(Update::Finished(game.clone()))?;
    assert!(matches!(
        advance(&mut core)?,
        Progress::Working {
            stage: "正在等待存档检查",
            ..
        }
    ));
    core.runtime(Update::PlayerSettled {
        task: game.clone(),
        run: Uuid::new_v4(),
        result: Ok(()),
    })?;
    assert_eq!(core.pending_player.get(&game), Some(&run));
    core.runtime(Update::PlayerSettled {
        task: game,
        run,
        result: Ok(()),
    })?;
    assert!(
        matches!(advance(&mut core)?, Progress::Complete { completed } if completed.len() == 1)
    );
    assert!(core.tasks.present(ordinary));
    assert!(requests.is_empty());
    Ok(())
}
