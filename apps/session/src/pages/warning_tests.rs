//! Exercise page grants and the non-activating state change on a disposable host.
use super::*;
use crate::focus::{Layer, Scene, Target};
use wdeck_launcher::ProcessIdentity;

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn warnings_actor_shares_one_reader_and_never_steals_focus() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    let home = Role::Home;
    let shell = Role::Shell;
    let base = Target::ui(home, 1, "home".into());
    core.focus.current = Some(Scene {
        base: base.clone(),
        layer: None,
    });
    core.focus.confirmed = true;
    core.push(home, View::Theme)?;
    let previous = core.pages.permits[&home].wire.revision;
    let game = uuid::Uuid::new_v4().to_string();
    core.tasks.groups.insert(game.clone(), vec![]);
    core.pending_launch.insert(game.clone(), Instant::now());
    core.monitor.warnings.confirm_for_test(&core.tasks);
    core.status();
    assert!(!core.status.has_warnings);
    core.open(home, Route::Warnings)?;
    assert!(core.pages.pending_reader.is_none());
    let history = core.notices.page(false);
    core.tasks.groups.insert(
        game.clone(),
        vec![ProcessIdentity {
            pid: 101,
            start_ticks: 202,
        }],
    );
    core.monitor.warnings.confirm_for_test(&core.tasks);
    core.status();
    assert!(core.status.has_warnings);
    assert_eq!(core.notices.page(false), history);
    assert_eq!(core.focus.active(), Some(base.clone()));
    assert_eq!(core.pages.permits[&home].wire.revision, previous);
    assert!(core.pages.pending_reader.is_none());

    core.focus.current = Some(Scene {
        base,
        layer: Some(Layer::new(shell, 2, false)),
    });
    let item = core.notices.push_local("通知", "保留警告");
    core.open_notice_feed(&item.id, item.generation)?;
    let feed = &core.pages.permits[&shell].wire;
    let token = feed.revision;
    assert_eq!(feed.fields[0].key, format!("notices.open.{}", item.id));
    assert!(feed.accepts(token, warnings::OPEN, ""));
    assert!(feed.shelf_root());
    core.field(shell, token, warnings::OPEN, String::new())?;
    assert_eq!(core.pages.view(shell), Some(View::Warnings));
    core.field(shell, token, "notices.clear", String::new())?;
    assert!(core.notices.contains(&item.id));
    let nested = &core.pages.permits[&shell].wire;
    assert!(!nested.floating_reader());
    assert!(nested.accepts(nested.revision, warnings::SWITCHER, ""));
    core.back(shell)?;
    assert_eq!(core.pages.view(shell), Some(View::Shelf(ShelfTab::Notices)));
    core.open(shell, Route::Warnings)?;
    core.back(shell)?;
    assert_eq!(core.pages.view(shell), Some(View::Shelf(ShelfTab::Notices)));
    let current = core.pages.permits[&shell].wire.revision;
    core.notice_presented(shell, core.focus.epoch, current, String::new());
    core.field(shell, current, "notices.clear", String::new())?;
    assert!(!core.notices.contains(&item.id));
    assert!(core.monitor.warnings.visible());
    assert!(core.pages.permits[&shell]
        .wire
        .field(warnings::OPEN)
        .is_some());
    core.open_shelf(Some(Reader::Warnings))?;
    let popup = &core.pages.permits[&shell].wire;
    assert!(popup.floating_reader());
    let stale = popup.revision;
    core.tasks.remove(&game);
    core.monitor.warnings.confirm_for_test(&core.tasks);
    core.render_page(shell)?;
    assert!(!core.status.has_warnings);
    assert_eq!(core.notices.page(false).fields, history.fields);
    assert!(core.pages.permits[&shell].wire.fields.is_empty());
    core.field(shell, stale, warnings::SWITCHER, String::new())?;
    assert_eq!(core.pages.view(shell), Some(View::Warnings));
    assert!(core.focus.valid(core.focus.epoch, shell));
    assert_eq!(core.pages.view(home), Some(View::Theme));
    assert_eq!(core.pages.shelf, ShelfTab::Notices);
    Ok(())
}

fn focus_host(
    core: &mut Core,
    signals: &crossbeam_channel::Receiver<Signal>,
    updates: &crossbeam_channel::Receiver<clients::Update>,
    role: Role,
) -> Result<()> {
    let timeout = crossbeam_channel::after(Duration::from_secs(12));
    while !core.focus.valid(core.focus.epoch, role) {
        crossbeam_channel::select! {
            recv(timeout) -> _ => anyhow::bail!("no {role:?} focus at epoch {}", core.focus.epoch),
            recv(updates) -> event => match event? {
                clients::Update::Request(r, epoch, request) => core.request(r, epoch, request)?,
                clients::Update::Lost(r, _) => anyhow::bail!("lost client {r:?}"),
            },
            recv(signals) -> event => match event? {
                Signal::Controller(x) => core.input(x)?,
                Signal::Display(x) => core.display(x)?,
                Signal::Power(x) => core.power(x)?,
                Signal::Ended(name) => anyhow::bail!("lost {name} service"),
                Signal::Chassis(_) | Signal::Network => unreachable!(),
            },
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home and Shell"]
fn warnings_actor_waits_for_cold_shell_and_drops_retargeted_requests() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, signals) = crossbeam_channel::unbounded();
    let (updates, requests) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    focus_host(&mut core, &signals, &requests, Role::Home)?;
    let original = core.focus.base().cloned();
    core.push(Role::Home, View::Theme)?;
    core.tasks.groups.insert(
        uuid::Uuid::new_v4().to_string(),
        vec![ProcessIdentity {
            pid: 888,
            start_ticks: 333,
        }],
    );
    core.monitor.warnings.confirm_for_test(&core.tasks);
    core.status();
    assert!(core.status.has_warnings);
    assert!(core.window_for(Role::Shell).is_none());
    core.open(Role::Home, Route::Warnings)?;
    let cold = core.focus.epoch;
    assert!(matches!(core.waiting, Some((Role::Shell, _, false, _))));
    core.go("home")?;
    focus_host(&mut core, &signals, &requests, Role::Home)?;
    assert!(core.focus.epoch > cold);
    assert!(core.pages.pending_reader.is_none());
    assert!(core.pages.view(Role::Shell).is_none());

    for warm in [false, true] {
        assert_eq!(core.window_for(Role::Shell).is_some(), warm);
        core.open(Role::Home, Route::Warnings)?;
        let start = core.focus.epoch;
        focus_host(&mut core, &signals, &requests, Role::Shell)?;
        assert_eq!(core.focus.epoch, start + u64::from(!warm));
        assert!(core.pages.pending_reader.is_none());
        assert_eq!(core.pages.view(Role::Shell), Some(View::Warnings));
        assert!(core.pages.permits[&Role::Shell].wire.floating_reader());
        assert_eq!(core.focus.base(), original.as_ref());
        core.back(Role::Shell)?;
        focus_host(&mut core, &signals, &requests, Role::Home)?;
        assert_eq!(core.focus.base(), original.as_ref());
        assert_eq!(core.pages.view(Role::Home), Some(View::Theme));
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home and Shell"]
fn warnings_actor_reissues_grants_even_when_same_named_targets_replace() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    core.focus.current = Some(Scene {
        base: Target::ui(SETTINGS, 1, "settings".into()),
        layer: Some(Layer::new(Role::Shell, 2, false)),
    });
    core.focus.confirmed = true;
    let proxy = |generation| warnings::ProxyWarning {
        generation,
        name: "同名代理".into(),
        endpoint: "同一终点".into(),
        reason: "无法连接代理服务器".into(),
        checked_at: "刚刚".into(),
        checking: false,
        actions: vec![warnings::ProxyAction::Retry],
    };
    core.set_test_warning(true)?;
    let history = core.notices.page(false);
    core.set_proxy_warning(Some(proxy(1)))?;
    core.push(Role::Shell, View::Warnings)?;
    let first = core.pages.permits[&Role::Shell].wire.revision;
    core.set_proxy_warning(Some(proxy(2)))?;
    let next = core.pages.permits[&Role::Shell].wire.revision;
    assert_ne!(first, next);
    core.field(Role::Shell, first, "warnings.proxy.1.retry", String::new())?;
    assert_eq!(core.pages.permits[&Role::Shell].wire.revision, next);
    core.set_proxy_warning(None)?;
    assert!(core.status.has_warnings);
    assert!(core.pages.permits[&Role::Shell].wire.fields.is_empty());
    core.set_test_warning(false)?;
    assert!(!core.status.has_warnings);
    assert_eq!(core.pages.permits[&Role::Shell].wire.body, "当前没有警告");
    assert_eq!(core.notices.page(false), history);
    Ok(())
}
