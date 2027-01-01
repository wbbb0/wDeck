//! A real actor and isolated clients, with both destructive queues disconnected.
use super::*;
use crate::{
    run::{Start, Update},
    workers::{SystemAction, Work},
};
use crossbeam_channel::Receiver;
use uuid::Uuid;
use wdeck_launcher::ProcessIdentity;

const HOME: Role = Role::Home;

struct Rig {
    core: Core,
    runtime: Receiver<Start>,
    system: Receiver<Work>,
    _temp: tempfile::TempDir,
    _signals: Receiver<Signal>,
    _clients: Receiver<clients::Update>,
}

impl Rig {
    fn new() -> Result<Self> {
        ensure!(enabled("WD_ISOLATED"), "isolated checks only");
        let temp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let (sender, runtime) = crossbeam_channel::unbounded();
        core.run.requests = sender;
        let system = core.workers.fixture_chassis();
        present_actor(&mut core, HOME)?;
        core.managed = true;
        core.monitor.sequence = 1;
        core.open(HOME, Route::Power)?;
        Ok(Self {
            core,
            runtime,
            system,
            _temp: temp,
            _signals,
            _clients,
        })
    }

    fn page(&self) -> &Page {
        &self.core.pages.permits[&HOME].wire
    }

    fn click(&mut self, key: &str) -> Result<()> {
        let page = self.page();
        assert!(page.accepts(page.revision, key, ""), "{key} on {}", page.id);
        self.core.field(HOME, page.revision, key, String::new())
    }

    fn probe(&mut self) -> Result<()> {
        let Start::SwitchProbe {
            reply,
            permit: Some(permit),
            probe,
        } = self.runtime.try_recv()?
        else {
            anyhow::bail!("expected preflight")
        };
        assert!(permit.current() && probe.system_exit);
        reply.send(Ok(()))?;
        self.core.power_tick()
    }

    fn begin(&mut self, key: &str) -> Result<u64> {
        self.click(key)?;
        let rev = self.page().revision;
        self.click("yes")?;
        assert_eq!(self.page().id, "power.wait");
        self.probe()?;
        self.core.power_tick()?;
        let Start::SwitchWindowSeat { reply, .. } = self.runtime.try_recv()? else {
            anyhow::bail!("expected window seat")
        };
        reply.send(Ok(Instant::now() + Duration::from_secs(1)))?;
        Ok(rev)
    }

    fn review(&self) {
        assert!(self.runtime.is_empty() && self.system.is_empty());
        assert_eq!(self.page().id, "power.force");
        assert_eq!(self.page().cursor, "cancel");
        assert_eq!(
            self.page()
                .field("power.force")
                .unwrap()
                .footer
                .as_ref()
                .unwrap()
                .emphasis,
            Emphasis::Danger
        );
    }

    fn game(&mut self) -> Result<(String, Uuid)> {
        let id = super::disk_tests::publish(&mut self.core)?.id();
        let run = Uuid::new_v4();
        self.core.tasks.stoppable.insert(id.clone(), run);
        self.core.tasks.local_runs.insert(id.clone(), run);
        self.core.tasks.groups.insert(
            id.clone(),
            vec![ProcessIdentity {
                pid: 12,
                start_ticks: 48,
            }],
        );
        Ok((id, run))
    }

    fn finish(&mut self, expected: SystemAction) -> Result<()> {
        if expected == SystemAction::Logout {
            self.core.power_tick()?;
        } else {
            self.probe()?;
        }
        let Work::System(action, seat) = self.system.try_recv()? else {
            anyhow::bail!("expected system preflight")
        };
        assert_eq!(action, expected);
        self.core.work(workers::Update::System {
            action,
            seat,
            result: Ok(()),
        })
    }
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_exit_checks_download_attempts_and_cannot_replay_a_cancelled_grant() -> Result<()> {
    use wdeck_storage::downloads::Destination;
    for (key, expected) in [
        ("return", SystemAction::Logout),
        ("desktop", SystemAction::Desktop),
        ("restart", SystemAction::Restart),
        ("off", SystemAction::Shutdown),
    ] {
        let mut rig = Rig::new()?;
        rig.click(key)?;
        let old = rig.page().revision;
        let d = &mut rig.core.downloads;
        d.live = true;
        let id = d.add(
            &rig.core.db,
            "https://example.invalid/game.zip?grant=temporary",
            "",
            Destination::select(&rig.core.paths.home)?,
            true,
        )?;
        rig.core.field(HOME, old, "yes", String::new())?;
        assert!(rig.runtime.is_empty() && rig.core.downloads.get(id).unwrap().live());
        let review = rig.page();
        assert_eq!(review.cursor, "cancel");
        assert!(review
            .field("exit.download.0")
            .unwrap()
            .detail
            .contains("临时链接"));
        assert!(!serde_json::to_string(review)?.contains("temporary"));
        let rev = review.revision;
        rig.click("yes")?;
        assert!(!rig.core.admit_task() && rig.core.downloads.drained());
        assert!(!rig.core.receive_browser_link(
            Uuid::new_v4(),
            crate::downloads::firefox::now_ns(),
            "https://example.invalid/late"
        ));
        rig.click("cancel")?;
        if expected != SystemAction::Logout {
            let Start::SwitchProbe {
                permit: Some(p), ..
            } = rig.runtime.try_recv()?
            else {
                anyhow::bail!("expected preflight")
            };
            assert!(!p.current());
        }
        rig.core.field(HOME, rev, "yes", String::new())?;
        assert!(rig.core.admit_task() && rig.runtime.is_empty() && rig.system.is_empty());
        rig.core.download_tick()?;
        assert!(!rig.core.downloads.get(id).unwrap().live());
        rig.click(key)?;
        rig.click("yes")?;
        rig.finish(expected)?;
        assert!(rig.core.done);
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_preview_exit_has_no_system_or_external_window_authority() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.core.managed = false;
    rig.core.tasks.windows.push(tasks::tests::window());
    rig.core.render_page(HOME)?;
    rig.click("exit")?;
    assert!(rig.page().field("exit.app.0").is_none());
    rig.click("yes")?;
    rig.core.power_tick()?;
    assert!(rig.core.done && rig.runtime.is_empty() && rig.system.is_empty());
    assert!(rig.core.control.transition.is_none());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_exit_requires_reconfirmation_after_an_application_restarts() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.core.tasks.groups.insert(
        "app:org.mozilla.firefox.desktop".into(),
        vec![ProcessIdentity {
            pid: 12,
            start_ticks: 48,
        }],
    );
    rig.click("restart")?;
    let old = rig.page().revision;
    assert!(rig
        .page()
        .field("exit.firefox")
        .unwrap()
        .detail
        .contains("中断"));
    rig.core
        .tasks
        .groups
        .get_mut("app:org.mozilla.firefox.desktop")
        .unwrap()[0]
        .start_ticks += 1;
    rig.click("yes")?;
    assert_ne!(old, rig.page().revision);
    assert!(rig.runtime.is_empty() && rig.system.is_empty());
    rig.click("cancel")?;
    rig.click("return")?;
    assert!(rig.page().field("yes").unwrap().disabled);
    assert!(rig.runtime.is_empty() && rig.system.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_power_cooperates_and_rechecks_the_final_guard() -> Result<()> {
    for key in ["off", "restart"] {
        let mut rig = Rig::new()?;
        rig.core.tasks.groups.insert(
            "app:demo".into(),
            vec![ProcessIdentity {
                pid: 12,
                start_ticks: 48,
            }],
        );
        rig.core.tasks.windows.push(tasks::tests::window());
        rig.begin(key)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let old = std::mem::replace(&mut rig.core.services.display, tx);
        let result = rig.core.power_tick();
        rig.core.services.display = old;
        result?;
        assert!(matches!(
            rx.try_recv()?,
            platform::Command::CheckedClose { window: 501, .. }
        ));
        assert!(rig.runtime.is_empty() && rig.system.is_empty());
        rig.core.tasks.windows.clear();
        rig.core.tasks.groups.clear();
        rig.core.power_tick()?;
        rig.probe()?;
        let Work::System(action, seat) = rig.system.try_recv()? else {
            anyhow::bail!("expected system guard")
        };
        assert_eq!(action, SystemAction::parse(key, false).unwrap());
        rig.core.monitor.install_pending = key == "restart";
        rig.core.work(workers::Update::System {
            action,
            seat,
            result: Ok(()),
        })?;
        assert_eq!(rig.core.done, key == "off");
        if key == "restart" {
            assert!(rig.core.control.power_exit.is_none() && rig.core.control.leaving.is_none());
            assert!(!rig.page().accepts(rig.page().revision, "yes", ""));
            let stale = rig.page().revision;
            rig.core.monitor.install_pending = false;
            rig.core.power_tick()?;
            rig.core.field(HOME, stale, "yes", String::new())?;
            assert!(rig.runtime.is_empty());
            rig.click("yes")?;
            rig.finish(SystemAction::Restart)?;
            assert!(rig.core.done);
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_power_keeps_dialogs_and_rejects_changed_targets() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.core.tasks.groups.insert(
        "app:demo".into(),
        vec![ProcessIdentity {
            pid: 12,
            start_ticks: 48,
        }],
    );
    rig.core.tasks.windows.push(tasks::tests::window());
    let old = rig.begin("restart")?;
    rig.core.power_tick()?;
    let mut modal = tasks::tests::window();
    modal.window += 1;
    modal.modal = true;
    modal.transient_for = Some(501);
    modal.kind = wdeck_platform::WindowKind::Dialog;
    rig.core.tasks.windows.push(modal);
    rig.core.power_tick()?;
    rig.review();
    assert!(rig
        .page()
        .field("power.item.0")
        .unwrap()
        .detail
        .contains("保存"));
    rig.core.field(HOME, old, "power.force", String::new())?;
    rig.review();
    rig.click("cancel")?;
    assert!(rig.core.control.power_exit.is_none());
    rig.begin("restart")?;
    rig.core.power_tick()?;
    rig.core.power_tick()?;
    rig.review();
    rig.core.tasks.groups.get_mut("app:demo").unwrap()[0].start_ticks += 1;
    rig.click("power.force")?;
    assert!(
        rig.core.control.power_exit.is_none() && rig.system.is_empty() && rig.runtime.is_empty()
    );
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_power_only_stops_confirmed_games_and_waits_for_player_settled() -> Result<()> {
    for failed in [false, true] {
        let mut rig = Rig::new()?;
        let (task, run) = rig.game()?;
        rig.begin("restart")?;
        rig.core.power_tick()?;
        rig.core.power_tick()?;
        rig.review();
        rig.click("power.force")?;
        rig.probe()?;
        rig.core.power_tick()?;
        let Start::Terminate {
            task: id,
            run: token,
            deadline,
            permit: Some(permit),
            ..
        } = rig.runtime.try_recv()?
        else {
            anyhow::bail!("expected verified stop")
        };
        assert!(permit.current() && id == task && token == run);
        rig.core.runtime(Update::EndResult {
            task: task.clone(),
            run,
            deadline,
            result: Ok(wdeck_launcher::EndDelivery::Complete),
        })?;
        rig.core.power_player_settled(&task, run, false);
        rig.core.runtime(Update::LocalExited {
            task: task.clone(),
            run,
        })?;
        rig.core.runtime(Update::Finished(task.clone()))?;
        rig.core.power_player_settled(&task, Uuid::new_v4(), false);
        rig.core.power_tick()?;
        assert!(rig.runtime.is_empty() && rig.system.is_empty());
        if failed {
            rig.core.power_player_settled(&task, run, true);
        }
        rig.core.runtime(Update::PlayerSettled {
            task,
            run,
            result: Ok(()),
        })?;
        rig.core.power_tick()?;
        if failed {
            assert!(!permit.current() && rig.core.control.power_exit.is_none());
            assert!(rig.runtime.is_empty() && rig.system.is_empty());
        } else {
            rig.finish(SystemAction::Restart)?;
            assert!(rig.core.done);
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_power_drafts_require_consent_and_focus_loss_revokes_it() -> Result<()> {
    let mut rig = Rig::new()?;
    let added = rig.core.workflow.add(&rig.core.db)?;
    let [wdeck_workflow::Outcome::Show(task)] = added.as_slice() else {
        anyhow::bail!("missing import")
    };
    let rev = rig.core.workflow.page(task).unwrap().revision;
    rig.core.workflow.field(
        &rig.core.db,
        task,
        rev,
        "pick-source",
        String::new(),
        |_, _, _| Ok(()),
    )?;
    let home = rig.core.focus.current.take();
    rig.core.focus.current = Some(focus::Scene {
        base: focus::Target::ui(Role::Import, 2, task.clone()),
        layer: None,
    });
    rig.core.bind_network_picker(8, 81);
    rig.core.focus.current = home;
    assert!(rig.core.network.blocks_switch() && !rig.core.network.writing());
    rig.begin("off")?;
    rig.core.power_tick()?;
    rig.core.power_tick()?;
    rig.review();
    assert!(rig
        .page()
        .field("power.item.0")
        .unwrap()
        .detail
        .contains("网络来源"));
    rig.core.network.forget_import(task);
    rig.click("power.force")?;
    assert!(
        rig.core.control.power_exit.is_none() && rig.runtime.is_empty() && rig.system.is_empty()
    );
    rig.core.back(HOME)?;
    rig.begin("off")?;
    rig.core.power_tick()?;
    rig.core.power_tick()?;
    rig.review();
    rig.core.back(HOME)?;
    assert_eq!(rig.core.workflow.cards().len(), 1);
    rig.begin("off")?;
    rig.core.power_tick()?;
    rig.core.power_tick()?;
    rig.review();
    rig.click("power.force")?;
    let Start::SwitchProbe {
        permit: Some(permit),
        ..
    } = rig.runtime.try_recv()?
    else {
        anyhow::bail!("expected force probe")
    };
    rig.core.focus.confirmed = false;
    rig.core.revoke_stale_power()?;
    assert!(!permit.current() && rig.system.is_empty() && rig.core.control.power_exit.is_none());
    assert_eq!(rig.core.workflow.cards().len(), 1);
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home and Shell"]
fn stop_actor_power_rehomes_the_sidebar_before_closing_its_game() -> Result<()> {
    use crate::focus::{Layer, Phase, Scene, Target};
    for host in [Role::Shell, Role::Switcher] {
        let mut rig = Rig::new()?;
        let (task, _) = rig.game()?;
        let core = &mut rig.core;
        core.ui
            .start(&core.paths.bin, host, &core.theme, &core.status)?;
        core.ui.fixture_window(HOME, 101);
        core.ui.fixture_window(host, 102);
        core.tasks.windows.push(tasks::tests::window());
        let mut scene = Scene {
            base: Target {
                task: task.clone(),
                role: None,
                window: 501,
                app_id: 10,
            },
            layer: Some(Layer::new(host, 102, false)),
        };
        if host == Role::Switcher {
            scene = scene.with_sidebar(true).unwrap();
        }
        core.focus.current = Some(scene);
        let shell = Role::Shell;
        core.open_shelf(None)?;
        core.open(shell, Route::Power)?;
        let before = core.pages.permits[&shell].wire.revision;
        core.field(shell, before, "off", String::new())?;
        let target = core.focus.target.clone().context("missing Home target")?;
        assert_eq!(target.base.role, Some(HOME));
        assert_eq!(target.active_host(), Some(host));
        assert!(rig.runtime.is_empty() && rig.system.is_empty());
        core.focus.phase = Phase::Present;
        core.present_scene(&target)?;
        core.focus.phase = Phase::Verify;
        core.focus
            .commit(core.focus.compositor)
            .context("candidate not committed")?;
        assert_eq!(core.pages.view(shell), Some(View::Confirm("off".into())));
        let rev = core.pages.permits[&shell].wire.revision;
        core.field(shell, rev, "yes", String::new())?;
        assert!(core.control.power_exit.is_some());
        rig.probe()?;
        rig.core.power_tick()?;
        let Start::SwitchWindowSeat { reply, .. } = rig.runtime.try_recv()? else {
            anyhow::bail!("expected seat check")
        };
        reply.send(Ok(Instant::now() + Duration::from_secs(1)))?;
        rig.core.power_tick()?;
        rig.core.tasks.windows.clear();
        rig.core.runtime(Update::LocalExited {
            task: task.clone(),
            run: rig.core.tasks.local_runs[&task],
        })?;
        rig.core.runtime(Update::Finished(task))?;
        rig.core.power_tick()?;
        assert_eq!(
            rig.core.focus.page_receiver(rig.core.focus.epoch, host),
            Some(shell)
        );
        assert!(rig.core.control.power_exit.is_some());
        rig.core.back(shell)?;
        assert!(rig.core.control.power_exit.is_none() && rig.system.is_empty());
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_power_steam_uses_verified_close_and_keeps_force_separate() -> Result<()> {
    // SteamRoot binds a directory to its dev/inode. Give only this subprocess
    // a synthetic HOME so that discovery cannot use an installed client.
    ensure!(enabled("WD_ISOLATED"));
    if !enabled("WD_POWER_FIXTURE") {
        let temp = tempfile::tempdir()?;
        fs::create_dir_all(temp.path().join(".local/share/Steam"))?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--test-threads=1",
                "stop_actor_power_steam_uses_verified_close",
            ])
            .env("HOME", temp.path())
            .env("WD_POWER_FIXTURE", "1")
            .env_remove("WDECK_PLATFORM")
            .status()?;
        ensure!(status.success(), "Steam fixture failed");
        return Ok(());
    }
    let root = wdeck_launcher::steam_root_state()
        .ready()
        .context("missing Steam fixture")?
        .clone();
    for success in [true, false] {
        let mut rig = Rig::new()?;
        let client = ProcessIdentity {
            pid: 23,
            start_ticks: 54,
        };
        let lease = wdeck_launcher::SteamClientLease {
            generation: Uuid::new_v4(),
            root: root.clone(),
            client,
        };
        rig.core.tasks.groups.insert("steam".into(), vec![client]);
        rig.core.tasks.steam_ready = true;
        rig.core.tasks.steam_census_current = true;
        rig.core.tasks.steam_lease = Some(lease.clone());
        rig.begin("off")?;
        rig.core.power_tick()?;
        rig.core.power_tick()?;
        let Start::ShutdownSteam {
            busy: false,
            restart: None,
            switch: Some(close),
        } = rig.runtime.try_recv()?
        else {
            anyhow::bail!("expected Steam shutdown")
        };
        assert_eq!(close.steam, lease);
        assert!(close.permit.current());
        if success {
            close.receipt.send(Ok(()))?;
            rig.core.power_tick()?;
            assert!(rig.runtime.is_empty() && rig.system.is_empty());
            rig.core.runtime(Update::Finished("steam".into()))?;
            rig.core.power_tick()?;
        } else {
            close.receipt.send(Err("Steam 尚未退出"))?;
            rig.core.power_tick()?;
            rig.review();
            assert!(rig
                .page()
                .field("power.item.0")
                .unwrap()
                .detail
                .contains("Steam"));
            rig.click("power.force")?;
            rig.probe()?;
            rig.core.power_tick()?;
        }
        rig.finish(SystemAction::Shutdown)?;
        assert!(rig.core.done);
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_power_preflights_the_whole_list_before_any_forced_stop() -> Result<()> {
    for changed in [false, true] {
        let mut rig = Rig::new()?;
        let (first, _) = rig.game()?;
        // A later game in the ordered list must block the earlier stop too.
        let mut other = rig
            .core
            .games
            .iter()
            .find(|g| g.id() == first)
            .unwrap()
            .clone();
        other.install.id = Uuid::from_u128(u128::MAX);
        other.install.name = "另一款游戏".into();
        let id = other.id();
        rig.core.games.push(other);
        let run = Uuid::new_v4();
        rig.core.tasks.groups.insert(
            id.clone(),
            vec![ProcessIdentity {
                pid: 38,
                start_ticks: 63,
            }],
        );
        rig.core.tasks.local_runs.insert(id.clone(), run);
        if changed {
            rig.core.tasks.stoppable.insert(id.clone(), run);
        }
        rig.begin("off")?;
        rig.core.power_tick()?;
        rig.core.power_tick()?;
        if changed {
            rig.review();
            rig.click("power.force")?;
            rig.probe()?;
            rig.core.tasks.stoppable.remove(&id);
            rig.core.power_tick()?;
            assert!(rig.core.control.power_exit.is_none());
        } else {
            assert_eq!(rig.page().id, "power.blocked");
            assert!(rig
                .page()
                .field("power.item.1")
                .unwrap()
                .detail
                .contains("游戏内"));
            assert!(rig.page().field("power.force").is_none());
            rig.core
                .field(HOME, rig.page().revision, "power.force", String::new())?;
            rig.click("cancel")?;
        }
        assert!(rig.runtime.is_empty() && rig.system.is_empty());
        assert!(!rig.core.activity.ending(&first));
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn stop_actor_power_unowned_windows_only_use_the_guarded_system_action() -> Result<()> {
    let mut rig = Rig::new()?;
    for i in 0..36 {
        let mut window = tasks::tests::window();
        window.window += i;
        window.title = format!("外部应用 {}", i + 1);
        rig.core.tasks.windows.push(window);
    }
    rig.begin("off")?;
    rig.core.power_tick()?;
    rig.core.power_tick()?;
    rig.review();
    assert!(rig.page().field("power.item.35").is_some());
    if let Some(path) = std::env::var_os("WD_POWER_REVIEW_FIXTURE") {
        fs::write(path, serde_json::to_vec(rig.page())?)?;
    }
    assert!(rig
        .page()
        .field("power.item.0")
        .unwrap()
        .detail
        .contains("外部窗口"));
    rig.click("power.force")?;
    rig.probe()?;
    rig.core.power_tick()?;
    rig.finish(SystemAction::Shutdown)?;
    assert!(rig.core.done && rig.runtime.is_empty());
    Ok(())
}
