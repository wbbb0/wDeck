//! Exercise update flows through the actual session and page permissions.
use super::*;
use updater::Screen;

const HOME: Role = Role::Home;
fn page(core: &Core) -> &Page {
    &core.pages.permits[&HOME].wire
}

fn pending_armada() -> wdeck_device::armada::Local {
    wdeck_device::armada::Local {
        current: "版本 A".into(),
        digest: "boot-A".into(),
        channel: "stable".into(),
        previous: None,
        previous_checksum: None,
        pending: Some("版本 B".into()),
        pending_digest: Some("boot-B".into()),
        rollback: false,
        channels: vec!["stable".into()],
        repository: "fixture".into(),
        helper: true,
    }
}

#[test]
#[ignore = "requires an isolated home, X11, Bubblewrap, and a built Home client"]
fn banana_actor_prepares_in_background_and_switches_only_when_idle() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    let (state, record) = updater::banana::State::actor_fixture(&core.paths);
    core.updater.banana = state;
    core.save_game(&record)?;
    let id = record.id();
    core.focus.current = Some(crate::focus::Scene {
        base: crate::focus::Target::ui(HOME, 1, "home".into()),
        layer: None,
    });
    core.focus.confirmed = true;
    let wait = |core: &mut Core, holding: bool| -> Result<()> {
        let until = Instant::now() + Duration::from_secs(20);
        while core.updater.banana.busy() && !(holding && core.updater.banana.waiting_for_games()) {
            ensure!(Instant::now() < until, "Banana task timed out");
            core.update_tick()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    };
    core.game_action(&id, GameAction::Runner(RunnerReadiness::Prepare))?;
    assert_eq!(page(&core).fields[0].key, "cancel");
    core.focus.epoch += 1;
    press(&mut core, "yes")?;
    assert!(!core.updater.banana.busy());
    core.pop(HOME)?;
    core.game_action(&id, GameAction::Runner(RunnerReadiness::Prepare))?;
    press(&mut core, "yes")?;
    assert!(core.preparing_game(record.install.id));
    core.pop(HOME)?;
    wait(&mut core, false)?;
    assert_eq!(
        core.runner_readiness(&record),
        Some(RunnerReadiness::Ready),
        "{}",
        core.updater.banana.message
    );
    assert!(core.pending_launch.is_empty());
    assert!(core.pages.view(HOME).is_none());
    let ticket = core.runner_ticket(&record)?.unwrap();
    core.push(HOME, View::Updates(Screen::Hub))?;
    press(&mut core, "updates.banana")?;
    press(&mut core, "banana.advanced")?;
    press(&mut core, "banana.rollback")?;
    let stale = page(&core).revision;
    press(&mut core, "cancel")?;
    core.field(HOME, stale, "yes", String::new())?;
    assert!(!core.updater.banana.busy());
    press(&mut core, "banana.rollback")?;
    press(&mut core, "yes")?;
    assert!(core.updater.prevent_sleep() && core.busy());
    wait(&mut core, true)?;
    assert!(core.updater.banana.waiting_for_games());
    assert_eq!(core.runner_readiness(&record), Some(RunnerReadiness::Busy));
    let cancel = page(&core).revision;
    core.updater.banana.progress = "等待游戏退出".into();
    core.render_page(HOME)?;
    assert_eq!(page(&core).revision, cancel);
    press(&mut core, "banana.cancel")?;
    wait(&mut core, false)?;
    assert_eq!(core.updater.banana.current().unwrap().tag, "build-2");
    press(&mut core, "banana.advanced")?;
    press(&mut core, "banana.rollback")?;
    press(&mut core, "yes")?;
    wait(&mut core, true)?;
    core.field(HOME, cancel, "banana.cancel", String::new())?;
    assert!(core.updater.banana.cancellable());
    drop(ticket);
    wait(&mut core, false)?;
    assert_eq!(core.updater.banana.current().unwrap().tag, "build-1");
    assert_eq!(core.runner_readiness(&record), Some(RunnerReadiness::Ready));
    Ok(())
}
fn press(core: &mut Core, key: &str) -> Result<()> {
    let p = page(core);
    assert!(
        p.accepts(p.revision, key, ""),
        "missing {key} on {} · {}",
        p.id,
        p.note
    );
    core.field(HOME, p.revision, key, String::new())
}
fn finish(core: &mut Core) -> Result<()> {
    let stop = Instant::now() + Duration::from_secs(25);
    while core.updater.frontend.busy() {
        ensure!(Instant::now() < stop, "frontend timed out");
        core.update_tick()?;
        std::thread::sleep(Duration::from_millis(8));
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn ally_update_center_routes_only_supported_sources() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    // Exercise the Ally source configuration without requiring actual Ally DMI.
    core.updater = updater::Center::without_armada_fixture(&core.db);
    core.push(HOME, View::Updates(Screen::Hub))?;
    let hub = page(&core);
    assert!(hub.field("armada").is_none());
    assert!(hub.field("client").is_some());
    assert!(hub.field("version.wdeck").is_some());
    assert_eq!(hub.fields.first().unwrap().key, "online");
    assert!(hub.field("updates.games").is_none());
    assert!(hub.field("updates.diagnostics").is_none());
    core.update_field(HOME, &Screen::Hub, "armada", "")?;
    assert_eq!(core.pages.view(HOME), Some(View::Updates(Screen::Hub)));
    core.update_task(true)?;
    assert_eq!(core.pages.view(HOME), Some(View::Updates(Screen::Hub)));

    core.push(HOME, View::Updates(Screen::Armada))?;
    assert_eq!(page(&core).note, "系统更新由当前发行版管理");
    assert!(page(&core).field("armada.reboot").is_none());
    core.update_field(HOME, &Screen::Armada, "armada.reboot", "")?;
    assert_eq!(core.pages.view(HOME), Some(View::Updates(Screen::Armada)));
    core.pop(HOME)?;
    press(&mut core, "client")?;
    assert_eq!(core.pages.view(HOME), Some(View::Updates(Screen::Steam)));
    core.pop(HOME)?;
    press(&mut core, "version.wdeck")?;
    assert_eq!(core.pages.view(HOME), Some(View::Updates(Screen::Frontend)));
    core.pop(HOME)?;
    press(&mut core, "advanced")?;
    assert!(page(&core).field("updates.games").is_some());
    assert!(page(&core).field("updates.diagnostics").is_some());
    core.pop(HOME)?;

    use wdeck_launcher::steam_update::Phase;
    for (phase, label, done, total) in [
        (Phase::Downloading(None), "正在下载", 0, 0),
        (Phase::Downloading(Some(27)), "正在下载", 27, 100),
        (Phase::Installing, "正在安装", 0, 0),
        (Phase::Verifying, "正在校验安装", 0, 0),
    ] {
        core.updater.phase = Some(phase);
        core.render_page(HOME)?;
        let meter = page(&core).field("steam.progress").unwrap();
        assert_eq!(meter.label, label);
        assert_eq!(meter.control, Control::Progress { done, total });
        assert_eq!(
            meter.value,
            if total == 0 {
                String::new()
            } else {
                format!("{done}%")
            }
        );
        assert!(!page(&core).accepts(page(&core).revision, &meter.key, ""));
        assert!(page(&core).field("steam.update").is_none());
    }
    press(&mut core, "client")?;
    assert!(page(&core).field("steam.progress").is_some());
    core.updater.phase = Some(Phase::Ready);
    core.pop(HOME)?;
    assert!(page(&core).field("steam.progress").is_none());
    assert!(page(&core).field("steam.restart").is_none());
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn armada_update_center_uses_vendor_total_and_revokes_stale_reboot() -> Result<()> {
    ensure!(enabled("WD_ISOLATED") && crate::update_guard::armada_supported());
    use wdeck_device::armada::Job;
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    core.push(HOME, View::Updates(Screen::Hub))?;
    let limit = Instant::now() + Duration::from_secs(10);
    while core.updater.system.busy() {
        ensure!(
            Instant::now() < limit,
            "local Armada inspection did not finish"
        );
        core.update_tick()?;
        std::thread::sleep(Duration::from_millis(8));
    }
    core.updater.job = Some(Job {
        id: "fixture".into(),
        action: "install".into(),
        state: "running".into(),
        progress: Some(72),
        error: None,
    });
    core.render_page(HOME)?;
    let meter = page(&core).field("armada.progress").unwrap();
    assert_eq!(meter.label, "正在下载并安装");
    assert_eq!(meter.value, "72%");
    assert!(page(&core).field("armada.reboot").is_none());

    core.updater.job.as_mut().unwrap().state = "done".into();
    core.updater.writable = true;
    core.updater.system.local = Some(pending_armada());
    core.render_page(HOME)?;
    assert!(page(&core).field("armada.progress").is_none());
    press(&mut core, "armada.reboot")?;
    let stale = page(&core).revision;
    assert!(page(&core).field("yes").is_some());
    core.updater.system.local.as_mut().unwrap().pending = Some("版本 C".into());
    core.render_page(HOME)?;
    assert!(page(&core).field("yes").is_none());
    core.field(HOME, stale, "yes", String::new())?;
    assert!(core.control.leaving.is_none());
    press(&mut core, "cancel")?;
    assert_eq!(
        page(&core).field("armada.reboot").unwrap().detail,
        "重启后使用 版本 C"
    );
    press(&mut core, "armada.reboot")?;
    // Project the already authorized exit without queuing a real power action.
    core.show_exit_wait(HOME, "restart");
    assert!(core.pages.waiting_for_exit(HOME));
    assert_eq!(page(&core).id, "leaving");
    core.pop(HOME)?;
    assert_eq!(page(&core).id, "updates");
    Ok(())
}

#[test]
#[ignore = "requires signed temporary release, isolated X11 and network namespaces"]
fn frontend_actor_bridge() -> Result<()> {
    ensure!(
        enabled("WD_ISOLATED") && enabled("WD_UPDATE_BRIDGE"),
        "isolated checks only"
    );
    let temp = tempfile::tempdir()?;
    let mut paths = fixture_paths(temp.path())?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths.clone(), false, tx, updates)?;
    // Leave the actual session and UI in the sandbox. The isolated installer
    // targets a second temporary data directory with an independent database.
    paths.home = std::env::var("WD_FRONTEND_HOME")?.into();
    paths.data = std::path::PathBuf::from(std::env::var("WD_FRONTEND_DATA")?).join("wdeck");
    let root = paths.home.join(".local/share/wdeck");
    let selected = root.join("current");
    paths.bin = root.join("releases/fixture-a/bin");
    core.updater.frontend.attach(&paths, true, 0);
    core.push(HOME, View::Updates(Screen::Frontend))?;
    let generation = core.updater.frontend.generation;
    // The hub allows querying all sources as soon as it opens, including
    // while the local inspection is still in progress. Coalesce presses.
    for _ in 0..3 {
        core.updater.frontend.request(updater::Request::Check);
    }
    finish(&mut core)?;
    assert_eq!(core.updater.frontend.generation, generation + 1);
    assert!(
        page(&core).field("frontend.install").is_some(),
        "{}",
        page(&core).note
    );
    press(&mut core, "frontend.advanced")?;
    assert!(page(&core).field("frontend.channel").is_some());
    core.pop(HOME)?;
    let install = page(&core).revision;
    press(&mut core, "frontend.install")?;
    assert!(core.updater.prevent_sleep() && core.busy());
    core.field(HOME, install, "frontend.install", String::new())?;
    assert!(page(&core).field("frontend.install").is_none());
    core.open_full_steam_library()?;
    assert!(!core.pending_launch.contains_key("steam"));
    let cancel = page(&core).revision;
    core.updater.frontend.progress = updater::Progress {
        label: "正在下载".into(),
        units: Some((42, 100)),
    };
    core.render_page(HOME)?;
    assert_eq!(page(&core).revision, cancel);
    press(&mut core, "frontend.cancel")?;
    finish(&mut core)?;
    assert!(selected.canonicalize()?.ends_with("fixture-a"));
    assert!(page(&core).field("frontend.install").is_none());
    press(&mut core, "online")?;
    finish(&mut core)?;
    core.pop(HOME)?;
    core.push(HOME, View::Updates(Screen::Hub))?;
    press(&mut core, "frontend.install")?;
    assert!(page(&core).field("frontend.progress").is_some());
    press(&mut core, "version.wdeck")?;
    core.field(HOME, cancel, "frontend.cancel", String::new())?;
    assert!(core.updater.frontend.cancellable());
    core.pop(HOME)?;
    core.pop(HOME)?;
    assert!(core.busy() && core.frontend_available() && !core.admit_task());
    core.execute(HOME, "exit")?;
    assert!(!core.done);
    core.push(HOME, View::Updates(Screen::Hub))?;
    finish(&mut core)?;
    assert!(
        selected.canonicalize()?.ends_with("fixture-b"),
        "{}",
        page(&core).note
    );
    assert!(page(&core).field("frontend.progress").is_none());
    assert_eq!(
        page(&core).field("frontend.selected").unwrap().label,
        "下次启动 wDeck 生效"
    );
    core.updater.writable = true;
    core.updater.system.local = Some(pending_armada());
    core.updater.expected_deployment_fixture(Some("boot-B"));
    core.render_page(HOME)?;
    assert!(!page(&core).field("armada.reboot").unwrap().disabled);
    assert!(!page(&core).field("frontend.reboot").unwrap().disabled);
    press(&mut core, "frontend.reboot")?;
    assert_eq!(page(&core).id, "confirm.restart");
    assert_eq!(page(&core).fields.first().unwrap().key, "cancel");
    let stale_reboot = page(&core).revision;
    core.updater.expected_deployment_fixture(Some("boot-C"));
    // Also reject an action already in flight, before the next page redraw.
    core.field(HOME, stale_reboot, "yes", String::new())?;
    assert!(core.control.leaving.is_none());
    assert!(page(&core).field("yes").is_none());
    press(&mut core, "cancel")?;
    for key in ["armada.reboot", "frontend.reboot"] {
        let action = page(&core).field(key).unwrap();
        assert!(action.disabled);
        assert!(!action.unavailable.is_empty());
    }
    core.updater.system.local = None;
    core.render_page(HOME)?;
    assert!(page(&core).field("frontend.reboot").unwrap().disabled);
    core.updater.writable = false;
    core.updater.expected_deployment_fixture(None);
    core.render_page(HOME)?;
    assert!(!page(&core).field("frontend.reboot").unwrap().disabled);
    press(&mut core, "version.wdeck")?;
    assert!(page(&core).field("online").is_none());
    press(&mut core, "frontend.advanced")?;
    press(&mut core, "frontend.rollback")?;
    press(&mut core, "yes")?;
    finish(&mut core)?;
    assert!(selected.canonicalize()?.ends_with("fixture-a"));
    assert!(page(&core).field("frontend.rollback").is_none());
    press(&mut core, "online")?;
    finish(&mut core)?;
    press(&mut core, "frontend.install")?;
    finish(&mut core)?;
    core.pop(HOME)?;
    paths.bin = root.join("releases/fixture-b/bin");
    core.updater.frontend = Default::default();
    core.updater.frontend.attach(&paths, true, 0);
    core.push(HOME, View::Updates(Screen::Frontend))?;
    finish(&mut core)?;
    let feed = paths.home.parent().unwrap().join("channel");
    fs::rename(&feed, feed.with_file_name("offline"))?;
    press(&mut core, "online")?;
    finish(&mut core)?;
    assert!(page(&core).note.contains("更新源"), "{}", page(&core).note);
    press(&mut core, "frontend.advanced")?;
    press(&mut core, "frontend.rollback")?;
    press(&mut core, "yes")?;
    finish(&mut core)?;
    assert!(
        selected.canonicalize()?.ends_with("fixture-a"),
        "{}",
        page(&core).note
    );
    Ok(())
}
