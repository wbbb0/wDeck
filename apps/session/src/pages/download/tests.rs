//! Exercise the real page grants and management lifecycle with queued work.
use super::*;

fn shown(core: &Core, screen: Screen) -> &Page {
    assert_eq!(core.pages.view(DOWNLOADS), Some(View::Download(screen)));
    let permit = &core.pages.permits[&DOWNLOADS];
    assert_eq!(permit.view, View::Download(screen));
    &permit.wire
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
    let row = format!("file.{id}");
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
    shown(&core, Screen::More);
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
    shown(&core, Screen::More);
    core.back(DOWNLOADS)?;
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
