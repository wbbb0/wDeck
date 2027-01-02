//! Exercise the real page grants and management lifecycle with queued work.
use super::*;

fn shown(core: &Core, screen: Screen) -> &Page {
    assert_eq!(core.pages.view(DOWNLOADS), Some(View::Download(screen)));
    let permit = &core.pages.permits[&DOWNLOADS];
    assert_eq!(permit.view, View::Download(screen));
    &permit.wire
}

#[test]
fn quick_target_changes_invalidate_progress_only_updates() {
    let list = |done, target| {
        let mut page = Page::download_list("", ["下载中", "已完成"], 0);
        page.push(Field::new("file.test", "file").download_with_navigation(
            done,
            100,
            "同一标签",
            target,
        ));
        page
    };
    let current = list(10, None);
    assert!(same_list(&current, &list(20, None)));
    for (action, expected) in [
        (Quick::Locate, Control::Jump),
        (Quick::Link, Control::Link),
        (Quick::Pause, Control::Action),
        (Quick::Restart, Control::Action),
        (Quick::Retry, Control::Action),
        (Quick::Resume, Control::Action),
    ] {
        let presentation = action.presentation();
        assert_eq!(quick_field(presentation).control, expected);
        assert_eq!(
            same_list(&current, &list(20, presentation.1)),
            expected == Control::Action
        );
    }
}

fn queued(core: &mut Core) -> Result<Uuid> {
    // Keep a real run permit but do not dispatch disk or HTTP work in UI tests.
    core.downloads.sleep(true);
    core.downloads.config.directory = Some(Destination::select(&core.paths.home)?);
    press(core, Screen::List, "downloads.add", "")?;
    let empty = shown(core, Screen::Add);
    assert!(!empty.accepts(empty.revision, "start", ""));
    press(
        core,
        Screen::Add,
        "url",
        "http://127.0.0.1/game.zip?ticket=transient",
    )?;
    let add = shown(core, Screen::Add);
    assert!(!serde_json::to_string(add)?.contains("transient"));
    let revision = add.revision;
    press(core, Screen::Add, "start", "")?;
    core.field(DOWNLOADS, revision, "start", String::new())?;
    assert_eq!(core.downloads.tasks.len(), 1);
    let id = core.downloads.tasks[0].id();
    core.refresh_downloads(true)?;
    assert!(!core.downloads.busy());
    assert!(core.pages.at_tool_root(DOWNLOADS));
    let list = shown(core, Screen::List);
    assert!(list.is_download_list());
    assert_eq!(list.field("downloads.more").unwrap().control, Control::Menu);
    assert_eq!(list.field("downloads.add").unwrap().control, Control::Link);
    let row = format!("file.{id}");
    assert!(matches!(
        list.field(&row).unwrap().control,
        Control::Download {
            quick_navigation: None,
            ..
        }
    ));
    for value in ["", "menu", "quick"] {
        assert!(list.accepts(list.revision, &row, value));
    }
    assert!(!list.accepts(list.revision, &row, "close"));
    Ok(id)
}

fn press(core: &mut Core, screen: Screen, key: &str, value: &str) -> Result<()> {
    let page = shown(core, screen);
    assert!(page.accepts(page.revision, key, value), "unavailable {key}");
    core.field(DOWNLOADS, page.revision, key, value.to_owned())
}

#[test]
#[ignore = "requires isolated X11 and built Home and Downloads"]
fn frame_actor_downloads_keep_then_pause_all_and_back_from_the_root() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let (tx, signals) = crossbeam_channel::unbounded();
    let (updates, requests) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    let pump = crate::frame::frame_pump(signals, requests.clone());
    pump(&mut core, false)?;
    core.open(Role::Home, Route::Downloads)?;
    pump(&mut core, false)?;
    let task = core.owner_task().context("missing Downloads instance")?;
    let id = queued(&mut core)?;
    let row = format!("file.{id}");
    let first = shown(&core, Screen::List).revision;

    // Let the client choose the action and return its own revision and serial.
    let nav = |core: &mut Core, button: Nav, expected: &str| -> Result<()> {
        assert!(core.focus.valid(core.focus.epoch, DOWNLOADS));
        let revision = core.pages.permits[&DOWNLOADS].wire.revision;
        core.emit_page(DOWNLOADS, Event::Navigate(button));
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match requests.recv_deadline(deadline)? {
                clients::Update::Request(role, epoch, msg) => {
                    let action = match &msg.command {
                        Command::Back => Some("back"),
                        Command::Field {
                            revision: rev,
                            key,
                            value,
                        } => {
                            assert_eq!(*rev, revision);
                            assert!(value.is_empty());
                            Some(key.as_str())
                        }
                        _ => None,
                    };
                    if let Some(key) = action {
                        assert_eq!((role, key), (DOWNLOADS, expected));
                        return core.request(role, epoch, msg);
                    }
                    core.request(role, epoch, msg)?;
                }
                clients::Update::Lost(role, epoch) => assert_ne!(core.ui.epoch(role), Some(epoch)),
            }
        }
    };

    nav(&mut core, Nav::B, "back")?;
    let prompt = shown(&core, Screen::Close).revision;
    nav(&mut core, Nav::B, "back")?;
    shown(&core, Screen::List);
    assert!(core.pages.at_tool_root(DOWNLOADS));
    core.field(DOWNLOADS, prompt, "close", String::new())?;
    assert!(!core.download_leaving());
    assert_eq!(core.downloads.count(), 1);

    nav(&mut core, Nav::B, "back")?;
    nav(&mut core, Nav::A, "keep")?;
    pump(&mut core, false)?;
    assert!(core.focus.valid(core.focus.epoch, Role::Home));
    assert!(core.downloads.get(id).unwrap().live());
    let card = core.card_list().into_iter().find(|c| c.id == task).unwrap();
    assert!(card.close_note.contains("1 项下载将暂停"));
    core.go(&task)?;
    pump(&mut core, false)?;
    assert_eq!(core.pages.management_task(DOWNLOADS), Some(task.as_str()));
    shown(&core, Screen::List);
    nav(&mut core, Nav::Select, "downloads.more")?;
    let more = shown(&core, Screen::More);
    assert_eq!(more.field("settings").unwrap().control, Control::Jump);
    assert_eq!(more.field("pause").unwrap().control, Control::Action);
    nav(&mut core, Nav::A, "pause")?;
    assert_eq!(core.downloads.count(), 0);
    assert!(core.pages.at_tool_root(DOWNLOADS));
    assert_ne!(shown(&core, Screen::List).revision, first);
    core.field(DOWNLOADS, first, &row, "quick".into())?;
    assert!(!core.downloads.get(id).unwrap().live());

    nav(&mut core, Nav::B, "back")?;
    let (home, epoch, proof) = pump(&mut core, true)?.context("missing Home frame")?;
    assert_eq!(home, Role::Home);
    assert!(core.download_leaving() && core.ui.alive(DOWNLOADS));
    core.request(home, epoch, proof)?;
    pump(&mut core, false)?;
    assert!(!core.known_task(&task) && !core.ui.alive(DOWNLOADS));
    assert!(!core.downloads.live && core.downloads.get(id).is_some());
    assert!(!core.pages.permits.contains_key(&DOWNLOADS));
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_downloads_close_after_caller_commit_and_revoke_on_loss() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    present_actor(&mut core, Role::Home)?;
    let category = View::System(SettingsCategory::Storage);
    core.open_management(ManagementKind::Settings, None, Some(category.clone()))?;
    let settings = present_actor(&mut core, SETTINGS)?;
    core.open(SETTINGS, Route::Downloads)?;
    assert!(core.waiting.is_none());
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.field(SETTINGS, revision, "download-settings", String::new())?;
    let page = View::Download(Screen::Settings);
    assert_eq!(core.pages.view(SETTINGS), Some(page.clone()));
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.field(SETTINGS, revision, "count", "2".into())?;
    assert_eq!(core.downloads.config.simultaneous, 3);
    let parked = core.pages.permits[&SETTINGS].wire.revision;

    core.download_notice_action(crate::notices::DownloadAction::Open)?;
    let task = present_actor(&mut core, DOWNLOADS)?;
    press(&mut core, Screen::List, "downloads.more", "")?;
    press(&mut core, Screen::More, "settings", "")?;
    let shared = shown(&core, Screen::Settings).field("count").unwrap();
    assert!(matches!(shared.control, Control::Choice { index: 2, .. }));
    press(&mut core, Screen::Settings, "count", "3")?;
    assert_eq!(core.downloads.config.simultaneous, 4);
    core.back(DOWNLOADS)?;
    shown(&core, Screen::List);
    let id = queued(&mut core)?;
    let row = format!("file.{id}");
    press(&mut core, Screen::List, &row, "menu")?;
    shown(&core, Screen::Menu(id));
    core.back(DOWNLOADS)?;
    press(&mut core, Screen::List, &row, "")?;
    shown(&core, Screen::Detail(id));
    core.back(DOWNLOADS)?;
    assert!(core.pages.at_tool_root(DOWNLOADS));

    let close = |core: &mut Core| -> Result<()> {
        core.back(DOWNLOADS)?;
        press(core, Screen::Close, "close", "")?;
        assert!(core.download_leaving());
        assert!(core.downloads.get(id).unwrap().live());
        assert!(core.known_task(&task));
        Ok(())
    };
    close(&mut core)?;
    core.abandon_management_entry("")?;
    core.go(&task)?;
    assert_eq!(present_actor(&mut core, DOWNLOADS)?, task);
    assert!(!core.download_leaving());
    close(&mut core)?;
    assert_eq!(present_actor(&mut core, SETTINGS)?, settings);
    assert_eq!(core.pages.view(SETTINGS), Some(page));
    let resumed = &core.pages.permits[&SETTINGS].wire;
    let shared = resumed.field("count").unwrap();
    assert!(matches!(shared.control, Control::Choice { index: 3, .. }));
    let revision = resumed.revision;
    core.field(SETTINGS, parked, "count", "0".into())?;
    assert_eq!(core.downloads.config.simultaneous, 4);
    core.back(SETTINGS)?;
    core.settings_return(revision, SettingsRoute::Downloads.parent())?;
    assert_eq!(core.pages.view(SETTINGS), Some(category));
    assert!(!core.known_task(&task) && !core.downloads.live);
    assert!(!core.downloads.get(id).unwrap().live());

    core.download_notice_action(crate::notices::DownloadAction::Details((id, 1)))?;
    let reopened = present_actor(&mut core, DOWNLOADS)?;
    assert_ne!(task, reopened);
    assert_eq!(shown(&core, Screen::List).cursor, row);
    assert_eq!(core.downloads.count(), 0);
    press(&mut core, Screen::List, &row, "quick")?;
    assert!(core.downloads.get(id).unwrap().live());
    let revision = shown(&core, Screen::List).revision;
    // A targeted notification can return without requesting that the active
    // queue be paused, unlike a normal launch of the Downloads application.
    core.back(DOWNLOADS)?;
    assert!(!core.download_leaving());
    assert_eq!(present_actor(&mut core, SETTINGS)?, settings);
    assert!(core.downloads.get(id).unwrap().live());
    assert!(core.known_task(&reopened));
    core.lost_management(DOWNLOADS)?;
    core.field(DOWNLOADS, revision, &row, "quick".into())?;
    assert!(!core.known_task(&reopened) && !core.downloads.live);
    assert!(!core.downloads.get(id).unwrap().live());
    assert!(core.pages.view(DOWNLOADS).is_none());
    assert!(core.known_task(&settings));
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_downloads_notification_cannot_reuse_a_different_draft() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    present_actor(&mut core, Role::Home)?;
    core.open(Role::Home, Route::Downloads)?;
    let task = present_actor(&mut core, DOWNLOADS)?;
    let id = queued(&mut core)?;
    let row = format!("file.{id}");
    // A previous transfer now needs an explicit fresh attempt.
    core.downloads.pause(Some(id));
    let record = &mut core.downloads.tasks[0].record;
    record.issued = true;
    record.problem = Some(Problem::Restart);
    let original = record.source;
    core.refresh_downloads(true)?;

    let other = "http://127.0.0.1/other.zip?ticket=unused";
    press(&mut core, Screen::List, "downloads.add", "")?;
    press(&mut core, Screen::Add, "url", other)?;
    let folder = temp.path().join("other");
    fs::create_dir(&folder)?;
    core.selected_download_directory(DOWNLOADS, folder)?;
    let late = core.downloads.io.recv_timeout(Duration::from_secs(5))?;
    core.go("home")?;
    present_actor(&mut core, Role::Home)?;
    core.download_notice_action(crate::notices::DownloadAction::Details((id, 1)))?;
    assert_eq!(present_actor(&mut core, DOWNLOADS)?, task);
    shown(&core, Screen::Add);
    assert_eq!(core.download_ui.draft.url, other);
    core.back(DOWNLOADS)?;
    press(&mut core, Screen::List, &row, "quick")?;
    press(&mut core, Screen::Restart(id), "ok", "")?;
    let record = &core.downloads.get(id).unwrap().record;
    assert_eq!(record.attempt, 2);
    assert_eq!(record.source, original);
    assert!(!core.downloads.busy());

    // Re-entering Add must not grant a delayed picker the new draft.
    press(&mut core, Screen::List, "downloads.add", "")?;
    core.download_io(late)?;
    let draft = &core.download_ui.draft;
    assert!(draft.url.is_empty());
    assert_eq!(draft.directory.as_ref().unwrap().path(), core.paths.home);
    core.back(DOWNLOADS)?;
    press(&mut core, Screen::List, &row, "quick")?;
    assert!(!core.downloads.get(id).unwrap().live());
    press(&mut core, Screen::List, &row, "menu")?;
    press(&mut core, Screen::Menu(id), "link", "")?;
    press(&mut core, Screen::Link(id), "url", other)?;
    press(&mut core, Screen::Link(id), "apply", "")?;
    press(&mut core, Screen::Restart(id), "ok", "")?;
    let record = &core.downloads.get(id).unwrap().record;
    assert_eq!(record.attempt, 3);
    assert_eq!(record.source, Link::parse(other)?.source);
    Ok(())
}

const BROWSER_URL: &str = "http://127.0.0.1/offer.zip?ticket=browser-private";

fn download_actor(check: impl FnOnce(&mut Core) -> Result<()>) -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated checks only");
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
    core.theme.reduced = true;
    present_actor(&mut core, Role::Home)?;
    core.downloads.config.directory = Some(Destination::select(&core.paths.home)?);
    check(&mut core)
}

fn browser_time() -> u64 {
    crate::downloads::firefox::now_ns()
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_browser_link_stops_at_browser_after_drilling_into_rules() -> Result<()> {
    download_actor(|core| {
        core.open(Role::Home, Route::Updates)?;
        let caller = present_actor(core, UPDATES)?;
        core.open_management(
            ManagementKind::Settings,
            None,
            Some(View::Download(Screen::Browser)),
        )?;
        present_actor(core, SETTINGS)?;
        let first = core.pages.permits[&SETTINGS].wire.revision;
        core.push(SETTINGS, View::Download(Screen::Rules))?;
        assert!(!core.at_management_landing(SETTINGS));
        core.back(SETTINGS)?;
        assert_eq!(
            core.pages.view(SETTINGS),
            Some(View::Download(Screen::Browser))
        );
        let rev = core.pages.permits[&SETTINGS].wire.revision;
        assert_ne!(first, rev);
        core.back(SETTINGS)?;
        core.settings_return(first, SettingsRoute::Downloads.parent())?;
        assert!(core.waiting.is_none());
        core.settings_return(rev, SettingsRoute::Downloads.parent())?;
        assert_eq!(present_actor(core, UPDATES)?, caller);
        assert!(core.pages.authorize(UPDATES, rev, "rules", "").is_none());
        Ok(())
    })
}

fn claim(core: &mut Core, id: Uuid, replace: bool) -> Result<()> {
    let feed = core.notices.page(false);
    let mut offers = feed
        .fields
        .iter()
        .filter(|f| f.label == "Firefox 发来一个链接");
    let header = offers.next().context("missing Firefox notice")?;
    assert!(offers.next().is_none());
    core.notices.action(feed.revision, &header.key)?;
    let expanded = core.notices.page(false);
    assert!(!serde_json::to_string(&expanded)?.contains("browser-private"));
    let crate::notices::Effect::Download(action) =
        core.notices.action(expanded.revision, "notices.action.0")?
    else {
        anyhow::bail!("missing browser action");
    };
    assert_eq!(action, crate::notices::DownloadAction::Browser(id, replace));
    core.download_notice_action(action)
}

fn no_browser_task(core: &Core) -> Result<()> {
    assert!(!core.downloads.busy() && core.downloads.tasks.is_empty());
    let rows: i64 = core
        .db
        .query_row("SELECT count(*) FROM downloads", [], |r| r.get(0))?;
    assert_eq!(rows, 0);
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_claim_needs_a_separate_single_request_start() -> Result<()> {
    download_actor(|core| {
        let id = Uuid::new_v4();
        let now = browser_time();
        assert!(!core.receive_browser_link(id, now - 11_000_000_000, BROWSER_URL));
        assert!(!core.receive_browser_link(id, now, "file:///tmp/offer.zip"));
        assert!(core.receive_browser_link(id, now, BROWSER_URL));
        assert!(core.receive_browser_link(id, now, BROWSER_URL));
        assert!(!core.receive_browser_link(id, now - 1, BROWSER_URL));
        assert!(!core.receive_browser_link(id, now, "http://127.0.0.1/other.zip"));
        let busy = Uuid::new_v4();
        assert!(!core.receive_browser_link(busy, now, BROWSER_URL));
        assert!(core.waiting.is_none() && !core.downloads.live);
        no_browser_task(core)?;

        claim(core, id, false)?;
        let task = core.waiting.as_ref().context("missing handoff")?.1.clone();
        assert_eq!(core.management.browser_offer(&task), Some(id));
        core.open_browser_offer(id)?;
        assert!(core.download_ui.draft.url.is_empty());
        no_browser_task(core)?;
        assert_eq!(present_actor(core, DOWNLOADS)?, task);
        let add = shown(core, Screen::Add);
        assert!(!serde_json::to_string(add)?.contains("browser-private"));
        assert!(matches!(
            add.field("once").unwrap().control,
            Control::Choice { index: 1, .. }
        ));
        assert_eq!(core.download_ui.draft.url, BROWSER_URL);
        assert!(core.download_ui.draft.once);
        assert!(!core.receive_browser_link(busy, now, BROWSER_URL));
        assert!(core.receive_browser_link(id, now, BROWSER_URL));
        core.open_browser_offer(id)?;
        assert!(core.waiting.is_none());
        assert!(!core.notices.retire_browser(id));
        no_browser_task(core)?;

        core.downloads.sleep(true);
        press(core, Screen::Add, "start", "")?;
        assert_eq!(core.downloads.tasks.len(), 1);
        let record = &core.downloads.tasks[0].record;
        assert_eq!(record.source, Link::parse(BROWSER_URL)?.source);
        assert!(!record.replay && !record.issued && record.plain.is_none());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_switcher_commits_download_selection_after_the_covered_base() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    for reduced in [true, false] {
        let temp = tempfile::tempdir()?;
        let (tx, signals) = crossbeam_channel::unbounded();
        let (updates, requests) = crossbeam_channel::unbounded();
        let mut core = Core::create(fixture_paths(temp.path())?, false, tx, updates)?;
        let pump = crate::frame::frame_pump(signals, requests);
        core.theme.reduced = true;
        core.downloads.config.directory = Some(Destination::select(&core.paths.home)?);
        pump(&mut core, false)?;
        core.open(Role::Home, Route::System)?;
        pump(&mut core, false)?;
        let id = Uuid::new_v4();
        assert!(core.receive_browser_link(id, browser_time(), BROWSER_URL));
        claim(&mut core, id, false)?;
        pump(&mut core, false)?;
        let task = core.owner_task().context("missing Downloads")?;
        assert!(core.at_management_landing(DOWNLOADS));
        if !reduced {
            core.layer(Role::Switcher, false)?;
            pump(&mut core, false)?;
            assert!(core.focus.valid(core.focus.epoch, Role::Switcher));
            core.theme.reduced = false;
            core.select_switcher_task(task.clone())?;
            assert!(core.reverse_exit(Role::Switcher)?);
            core.theme.reduced = true;
            core.return_from_layer()?;
            pump(&mut core, false)?;
            assert!(
                core.at_management_landing(DOWNLOADS),
                "a cancelled expansion must preserve the caller"
            );
        }
        core.go("home")?;
        pump(&mut core, false)?;
        core.layer(Role::Switcher, false)?;
        pump(&mut core, false)?;
        assert!(core.focus.valid(core.focus.epoch, Role::Switcher));
        core.theme.reduced = reduced;
        core.select_switcher_task(task.clone())?;
        if !reduced {
            core.finish_motion()?;
            core.finish_motion()?;
        }
        assert!(core
            .focus
            .target
            .as_ref()
            .is_some_and(|s| s.base.task == task && s.active_host() == Some(Role::Switcher)));
        pump(&mut core, false)?;
        assert!(core.focus.valid(core.focus.epoch, DOWNLOADS));
        shown(&core, Screen::Add);
        assert!(!core.at_management_landing(DOWNLOADS));
        core.back(DOWNLOADS)?;
        assert!(core.focus.valid(core.focus.epoch, DOWNLOADS));
        shown(&core, Screen::List);
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_offer_back_returns_to_its_host_unless_manually_resumed() -> Result<()> {
    download_actor(|core| {
        core.open(Role::Home, Route::System)?;
        let settings = present_actor(core, SETTINGS)?;
        for manual in [false, true] {
            let id = Uuid::new_v4();
            assert!(core.receive_browser_link(id, browser_time(), BROWSER_URL));
            claim(core, id, false)?;
            let task = present_actor(core, DOWNLOADS)?;
            shown(core, Screen::Add);
            assert!(core.at_management_landing(DOWNLOADS));
            if manual {
                core.manual_management_switch(&task);
            } else {
                core.back(DOWNLOADS)?;
                core.abandon_management_entry("")?;
                core.go(&task)?;
                assert_eq!(present_actor(core, DOWNLOADS)?, task);
                assert_eq!(core.download_ui.draft.url, BROWSER_URL);
                assert!(core.at_management_landing(DOWNLOADS));
            }
            core.back(DOWNLOADS)?;
            if manual {
                assert!(core.waiting.is_none());
            } else {
                shown(core, Screen::Add);
                assert_eq!(present_actor(core, SETTINGS)?, settings);
            }
            shown(core, Screen::List);
            assert!(core.download_ui.draft.url.is_empty());
        }
        no_browser_task(core)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_rechecks_the_draft_and_notice_at_commit() -> Result<()> {
    download_actor(|core| {
        core.open(Role::Home, Route::Downloads)?;
        let task = present_actor(core, DOWNLOADS)?;
        press(core, Screen::List, "downloads.add", "")?;
        press(core, Screen::Add, "url", "http://127.0.0.1/original.zip")?;
        let stale = Uuid::new_v4();
        assert!(core.receive_browser_link(stale, browser_time(), BROWSER_URL));
        press(core, Screen::Add, "name", "edited.zip")?;
        let edited = core.download_ui.draft.clone();
        claim(core, stale, true)?;
        assert!(core.waiting.is_none());
        assert!(core.download_ui.draft == edited);

        core.go("home")?;
        present_actor(core, Role::Home)?;
        let revoked = Uuid::new_v4();
        assert!(core.receive_browser_link(revoked, browser_time(), BROWSER_URL));
        claim(core, revoked, true)?;
        assert_eq!(core.management.browser_offer(&task), Some(revoked));
        assert!(core.notices.retire_browser(revoked));
        assert_eq!(present_actor(core, DOWNLOADS)?, task);
        shown(core, Screen::Add);
        assert!(core.download_ui.draft == edited);

        core.go("home")?;
        present_actor(core, Role::Home)?;
        let changed = Uuid::new_v4();
        assert!(core.receive_browser_link(changed, browser_time(), BROWSER_URL));
        claim(core, changed, true)?;
        // Model a directory result arriving after approval and before presentation.
        core.download_ui.draft.directory = None;
        let latest = core.download_ui.draft.clone();
        assert_eq!(present_actor(core, DOWNLOADS)?, task);
        assert!(core.download_ui.draft == latest);

        core.go("home")?;
        present_actor(core, Role::Home)?;
        let current = Uuid::new_v4();
        assert!(core.receive_browser_link(current, browser_time(), BROWSER_URL));
        core.open_browser_offer(stale)?;
        assert!(core.waiting.is_none());
        claim(core, current, true)?;
        core.commit_browser_offer(revoked)?;
        assert!(core.download_ui.draft == latest);
        assert_eq!(present_actor(core, DOWNLOADS)?, task);
        shown(core, Screen::Add);
        let draft = &core.download_ui.draft;
        assert_eq!(draft.url, BROWSER_URL);
        assert!(draft.name.is_empty() && draft.once && draft.replacement.is_none());
        no_browser_task(core)
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_abandon_and_close_revoke_pending_handoffs() -> Result<()> {
    download_actor(|core| {
        core.open(Role::Home, Route::Downloads)?;
        let task = present_actor(core, DOWNLOADS)?;
        core.go("home")?;
        present_actor(core, Role::Home)?;
        let aborted = Uuid::new_v4();
        assert!(core.receive_browser_link(aborted, browser_time(), BROWSER_URL));
        claim(core, aborted, false)?;
        core.abandon_management_entry("")?;
        core.go(&task)?;
        assert_eq!(present_actor(core, DOWNLOADS)?, task);
        core.commit_browser_offer(aborted)?;
        shown(core, Screen::List);
        assert!(!core.notices.retire_browser(aborted));

        let old = Uuid::new_v4();
        let sent = browser_time();
        assert!(core.receive_browser_link(old, sent, BROWSER_URL));
        core.back(DOWNLOADS)?;
        assert!(core.download_leaving());
        core.open_browser_offer(old)?;
        assert!(!core.receive_browser_link(Uuid::new_v4(), browser_time(), BROWSER_URL));
        present_actor(core, Role::Home)?;
        assert!(!core.known_task(&task) && !core.downloads.live);
        assert!(!core.receive_browser_link(Uuid::new_v4(), sent, BROWSER_URL));
        core.open_browser_offer(old)?;
        assert!(core.waiting.is_none());
        core.open(Role::Home, Route::Downloads)?;
        assert_ne!(present_actor(core, DOWNLOADS)?, task);
        core.open_browser_offer(old)?;
        core.commit_browser_offer(old)?;
        shown(core, Screen::List);
        assert!(core.waiting.is_none() && core.download_ui.draft.url.is_empty());
        no_browser_task(core)
    })
}

fn directory_report(core: &mut Core, role: Role, folder: &str) -> Result<downloads::work::Report> {
    let path = core.paths.home.join(folder);
    fs::create_dir(&path)?;
    core.selected_download_directory(role, path)?;
    Ok(core.downloads.io.recv_timeout(Duration::from_secs(5))?)
}

#[test]
#[ignore = "requires isolated X11 and built Home and Files"]
fn frame_actor_firefox_replacement_withdraws_the_old_directory_tab() -> Result<()> {
    download_actor(|core| {
        core.open(Role::Home, Route::Downloads)?;
        let task = present_actor(core, DOWNLOADS)?;
        press(core, Screen::List, "downloads.add", "")?;
        let late = directory_report(core, DOWNLOADS, "old-location")?;
        press(core, Screen::Add, "directory", "")?;
        core.ui
            .start(&core.paths.bin, Role::Files, &core.theme, &core.status)?;
        let epoch = core.ui.epoch(Role::Files).context("missing Files")?;
        core.show_file_requests();
        let (request, _) = core
            .file_requests
            .open_selections()
            .next()
            .context("missing picker")?;
        let path = core.paths.home.join("old-tab");
        fs::create_dir(&path)?;
        let browse = BrowseRequest {
            path: path.clone(),
            browser: 9,
            serial: 11,
            ..Default::default()
        };
        core.file_tab_lifecycle(
            epoch,
            FileTabCommand::Opened {
                request,
                browser: browse.browser,
            },
        )?;
        assert!(core.file_requests.browsing(epoch, &browse));
        let snapshot = wdeck_browse::scan(&browse, &path, &path, None, || true).unwrap();
        let listing = snapshot.page(&browse);
        let proof = crate::file_requests::PickPage::from_snapshot(&listing, &snapshot).unwrap();
        core.file_requests.listed(epoch, &listing, proof);
        core.finish_file_request(
            epoch,
            core.focus.epoch,
            request,
            browse.browser,
            browse.serial,
            Some(FileChoice::Current),
        )?;
        assert!(core.file_requests.checking_selection());
        core.go("home")?;
        present_actor(core, Role::Home)?;
        let id = Uuid::new_v4();
        assert!(core.receive_browser_link(id, browser_time(), BROWSER_URL));
        claim(core, id, true)?;
        assert!(core.file_requests.pending_for(DOWNLOADS));
        assert_eq!(present_actor(core, DOWNLOADS)?, task);
        assert!(!core.file_requests.pending_for(DOWNLOADS));
        core.verified_file(
            request,
            Some(PickedPath {
                path,
                directory: true,
                entry_hint: None,
            }),
        )?;
        core.download_io(late)?;
        assert_eq!(core.downloads.locations, 0);
        assert_eq!(core.download_ui.draft.url, BROWSER_URL);
        assert_eq!(
            core.download_ui.draft.directory.as_ref().unwrap().path(),
            core.paths.home
        );
        no_browser_task(core)
    })
}

fn download_settings_actor(core: &mut Core) -> Result<String> {
    core.open_management(
        ManagementKind::Settings,
        None,
        Some(View::System(SettingsCategory::Storage)),
    )?;
    let task = present_actor(core, SETTINGS)?;
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.field(SETTINGS, revision, "download-settings", String::new())?;
    assert_eq!(
        core.pages.view(SETTINGS),
        Some(View::Download(Screen::Settings))
    );
    Ok(task)
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_settings_return_to_the_correct_owner_and_revoke_old_controls() -> Result<()>
{
    download_actor(|core| {
        download_settings_actor(core)?;
        let settings = core.pages.permits[&SETTINGS].wire.revision;
        core.field(SETTINGS, settings, "browser", String::new())?;
        let browser = core.pages.permits[&SETTINGS].wire.clone();
        assert_eq!(
            core.pages.view(SETTINGS),
            Some(View::Download(Screen::Browser))
        );
        assert!(browser.field("enable").is_some() && browser.field("install").is_none());
        core.back(SETTINGS)?;
        assert_eq!(
            core.pages.view(SETTINGS),
            Some(View::Download(Screen::Settings))
        );
        let returned = &core.pages.permits[&SETTINGS].wire;
        assert_eq!(returned.cursor, "browser");
        let revision = returned.revision;
        assert!(core
            .pages
            .authorize(SETTINGS, browser.revision, "enable", "")
            .is_none());
        core.back(SETTINGS)?;
        core.refresh_browser_downloads()?;
        core.settings_return(revision, SettingsRoute::Downloads.parent())?;
        assert_eq!(
            core.pages.view(SETTINGS),
            Some(View::System(SettingsCategory::Storage))
        );

        core.show_download(None)?;
        present_actor(core, DOWNLOADS)?;
        press(core, Screen::List, "downloads.more", "")?;
        press(core, Screen::More, "settings", "")?;
        press(core, Screen::Settings, "browser", "")?;
        let own = shown(core, Screen::Browser);
        assert_eq!(own.fields, browser.fields);
        assert!(core
            .pages
            .authorize(DOWNLOADS, browser.revision, "enable", "")
            .is_none());
        core.back(DOWNLOADS)?;
        shown(core, Screen::Settings);
        core.back(DOWNLOADS)?;
        shown(core, Screen::List);
        assert!(!core.download_leaving());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_firefox_intent_survives_back_and_failed_enqueue_until_commit() -> Result<()> {
    download_actor(|core| {
        let id = Uuid::new_v4();
        let url = "http://127.0.0.1/release.zip";
        core.db.execute(
            "INSERT INTO firefox_handoffs(id,profile,url,result) VALUES(?1,?2,?3,'pending')",
            rusqlite::params![id.to_string(), Uuid::new_v4().to_string(), url],
        )?;
        core.browser_downloads = downloads::firefox::State::open(false, &core.paths, &core.db)?;
        core.show_download(Some(id))?;
        present_actor(core, DOWNLOADS)?;
        core.downloads.sleep(true);
        let key = format!("intent.{id}");
        assert_eq!(shown(core, Screen::List).cursor, key);
        assert!(matches!(
            shown(core, Screen::List).field(&key).unwrap().control,
            Control::Download {
                quick_navigation: Some(Navigation::Child),
                ..
            }
        ));
        let recover = |core: &mut Core| -> Result<()> {
            press(core, Screen::List, &key, "")?;
            assert_eq!(
                shown(core, Screen::Intent(id))
                    .field("recover")
                    .unwrap()
                    .control,
                Control::Jump
            );
            press(core, Screen::Intent(id), "recover", "")?;
            let add = shown(core, Screen::Add);
            assert!(!add.accepts(add.revision, "url", "http://127.0.0.1/other.zip"));
            assert_eq!(core.download_ui.draft.handoff, Some(id));
            Ok(())
        };
        recover(core)?;
        let draft = core.download_ui.draft.clone();
        core.download_notice_action(crate::notices::DownloadAction::Firefox(id))?;
        present_actor(core, DOWNLOADS)?;
        shown(core, Screen::Add);
        assert!(core.download_ui.draft == draft);
        core.back(DOWNLOADS)?;
        shown(core, Screen::Intent(id));
        assert!(core.download_ui.draft.url.is_empty());
        core.back(DOWNLOADS)?;
        assert!(shown(core, Screen::List).field(&key).is_some());
        no_browser_task(core)?;
        recover(core)?;
        core.db.execute_batch(
            "CREATE TEMP TRIGGER failed_insert BEFORE INSERT ON downloads
             BEGIN SELECT RAISE(ABORT,'simulated write failure'); END;",
        )?;
        assert!(press(core, Screen::Add, "start", "").is_err());
        no_browser_task(core)?;
        assert_eq!(core.browser_downloads.intents()[0].id, id);
        core.db.execute_batch("DROP TRIGGER failed_insert")?;
        let revision = shown(core, Screen::Add).revision;
        press(core, Screen::Add, "start", "")?;
        core.field(DOWNLOADS, revision, "start", String::new())?;
        assert_eq!(core.downloads.tasks.len(), 1);
        assert!(core.browser_downloads.intents().is_empty());
        assert!(shown(core, Screen::List).field(&key).is_none());
        let result: (String, Option<String>) = core.db.query_row(
            "SELECT result,url FROM firefox_handoffs WHERE id=?1",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(result, ("queued".into(), None));
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_downloads_duplicate_details_keep_the_add_form_and_skip_the_prompt() -> Result<()> {
    download_actor(|core| {
        core.open(Role::Home, Route::Downloads)?;
        let task = present_actor(core, DOWNLOADS)?;
        let id = queued(core)?;
        press(core, Screen::List, "downloads.add", "")?;
        let source = core.pages.tool_entry(DOWNLOADS);
        press(
            core,
            Screen::Add,
            "url",
            "http://127.0.0.1/game.zip?ticket=transient",
        )?;
        press(core, Screen::Add, "name", "my-copy.zip")?;
        let draft = core.download_ui.draft.clone();
        press(core, Screen::Add, "start", "")?;
        shown(core, Screen::Duplicate(id));
        core.back(DOWNLOADS)?;
        assert_eq!(core.pages.tool_entry(DOWNLOADS), source);
        press(core, Screen::Add, "start", "")?;
        let stale = shown(core, Screen::Duplicate(id)).revision;
        press(core, Screen::Duplicate(id), "show", "")?;
        shown(core, Screen::Detail(id));
        core.field(DOWNLOADS, stale, "copy", String::new())?;
        assert_eq!(core.downloads.tasks.len(), 1);
        press(core, Screen::Detail(id), "link", "")?;
        assert!(shown(core, Screen::Link(id))
            .field("url")
            .unwrap()
            .value
            .is_empty());
        press(core, Screen::Link(id), "url", BROWSER_URL)?;
        core.back(DOWNLOADS)?;
        shown(core, Screen::Detail(id));
        core.go("home")?;
        present_actor(core, Role::Home)?;
        core.show_download(Some(id))?;
        assert_eq!(present_actor(core, DOWNLOADS)?, task);
        core.manual_management_switch(&task);
        shown(core, Screen::Detail(id));
        core.back(DOWNLOADS)?;
        assert_eq!(core.pages.tool_entry(DOWNLOADS), source);
        assert!(core.download_ui.draft == draft);
        assert_eq!(
            shown(core, Screen::Add).field("name").unwrap().value,
            "my-copy.zip"
        );
        press(core, Screen::Add, "start", "")?;
        press(core, Screen::Duplicate(id), "show", "")?;
        press(core, Screen::Detail(id), "first", "")?;
        assert_eq!(core.pages.tool_entry(DOWNLOADS), source);
        assert!(core.download_ui.draft == draft);
        press(core, Screen::Add, "start", "")?;
        press(core, Screen::Duplicate(id), "copy", "")?;
        shown(core, Screen::List);
        assert_eq!(core.downloads.tasks.len(), 2);
        assert!(core.download_ui.draft.url.is_empty());
        Ok(())
    })
}

#[test]
fn settings_cannot_authorize_browser_transfer_controls_or_recovery() {
    let id = Uuid::new_v4();
    let mut pages = Pages::default();
    for screen in [
        Screen::Firefox(id, 1, 1, TaskPage::Cancel),
        Screen::Intent(id),
        Screen::Discard(id),
    ] {
        let view = View::Download(screen);
        pages.stacks.insert(SETTINGS, vec![view.clone()]);
        let page = pages.grant(SETTINGS, view, confirm("确认", "测试", "确认"));
        assert!(page.accepts(page.revision, "ok", ""));
        assert!(pages.authorize(SETTINGS, page.revision, "ok", "").is_none());
    }
    let view = View::Download(Screen::Rules);
    pages.stacks.insert(SETTINGS, vec![view.clone()]);
    let page = pages.grant(
        SETTINGS,
        view.clone(),
        Page::new("downloads.rules", "直链规则")
            .fields([Field::new("rule-url", "公开直链").edit(1024)]),
    );
    assert!(pages.settings_editor_allowed(page.revision, "rule-url"));
    let next = pages.grant(
        SETTINGS,
        view,
        Page::new("downloads.rules", "直链规则")
            .fields([Field::new("rule-url", "公开直链").password()]),
    );
    assert!(!pages.settings_editor_allowed(page.revision, "rule-url"));
    assert!(!pages.settings_editor_allowed(next.revision, "rule-url"));
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_downloads_directory_reports_belong_to_their_own_host() -> Result<()> {
    download_actor(|core| {
        let settings = download_settings_actor(core)?;
        let configured = directory_report(core, SETTINGS, "default")?;
        core.download_notice_action(crate::notices::DownloadAction::Open)?;
        present_actor(core, DOWNLOADS)?;
        press(core, Screen::List, "downloads.add", "")?;
        let chosen = directory_report(core, DOWNLOADS, "only-this-task")?;
        core.download_io(configured)?;
        assert_eq!(
            core.downloads.config.directory.as_ref().unwrap().path(),
            core.paths.home.join("default")
        );
        assert_eq!(
            core.download_ui.draft.directory.as_ref().unwrap().path(),
            core.paths.home
        );
        core.download_io(chosen)?;
        assert_eq!(
            core.download_ui.draft.directory.as_ref().unwrap().path(),
            core.paths.home.join("only-this-task")
        );
        core.go(&settings)?;
        present_actor(core, SETTINGS)?;
        let parked = directory_report(core, SETTINGS, "after-close")?;
        core.download_notice_action(crate::notices::DownloadAction::Open)?;
        present_actor(core, DOWNLOADS)?;
        core.downloads.sleep(true);
        press(core, Screen::Add, "url", BROWSER_URL)?;
        press(core, Screen::Add, "start", "")?;
        assert_eq!(
            core.downloads.tasks[0].record.dest.path(),
            core.paths.home.join("only-this-task")
        );
        core.lost_management(DOWNLOADS)?;
        core.download_io(parked)?;
        assert_eq!(
            core.downloads.config.directory.as_ref().unwrap().path(),
            core.paths.home.join("after-close")
        );
        assert_eq!(core.downloads.locations, 0);
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated X11 and built Home"]
fn frame_actor_downloads_directory_cancel_cannot_land_on_a_reopened_page() -> Result<()> {
    download_actor(|core| {
        download_settings_actor(core)?;
        let cancelled = directory_report(core, SETTINGS, "cancelled")?;
        let revision = core.pages.permits[&SETTINGS].wire.revision;
        core.back(SETTINGS)?;
        core.download_io(cancelled)?;
        core.settings_return(revision, SettingsRoute::Downloads.parent())?;
        assert_eq!(
            core.pages.view(SETTINGS),
            Some(View::System(SettingsCategory::Storage))
        );
        let revision = core.pages.permits[&SETTINGS].wire.revision;
        core.field(SETTINGS, revision, "download-settings", String::new())?;
        let redirected = directory_report(core, SETTINGS, "redirected")?;
        core.navigate_settings(View::System(SettingsCategory::Storage), SettingsMove::Open)?;
        let revision = core.pages.permits[&SETTINGS].wire.revision;
        core.field(SETTINGS, revision, "download-settings", String::new())?;
        assert_eq!(
            core.pages.view(SETTINGS),
            Some(View::Download(Screen::Settings))
        );
        core.download_io(redirected)?;
        let lost = directory_report(core, SETTINGS, "retired")?;
        core.lost_management(SETTINGS)?;
        download_settings_actor(core)?;
        core.download_io(lost)?;
        assert_eq!(
            core.downloads.config.directory.as_ref().unwrap().path(),
            core.paths.home
        );
        assert_eq!(core.downloads.locations, 0);
        Ok(())
    })
}

#[path = "tests/connection.rs"]
mod connection;
