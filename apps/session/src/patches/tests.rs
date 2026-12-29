//! The actor drives real management bindings, permitted pages and receipts
//! against a disposable library. No real Steam installation is accessed.
use super::*;
use crate::{file_requests::PickPage, pages::present_actor};
use wdeck_launcher::{SteamCatalog, SteamGame, SteamInstallState, SteamInstallation};

fn activate(core: &mut Core, role: Role, task: &str) -> Result<()> {
    core.waiting = None;
    core.focus.current = Some(focus::Scene {
        base: focus::Target::ui(role, role.app_id(), task.to_owned()),
        layer: None,
    });
    core.focus.phase = focus::Phase::Idle;
    core.focus.confirmed = true;
    core.patch_focus_changed()
}

fn game(core: &mut Core) -> Result<Uuid> {
    let library = core.paths.home.join("Steam");
    let catalog = SteamCatalog {
        games: vec![SteamGame {
            app_id: "42".into(),
            title: "示例".into(),
            demo: false,
            artwork: Default::default(),
            installations: vec![SteamInstallation {
                path: library.join("steamapps/common/Example"),
                library,
                state: SteamInstallState::Ready,
                build_id: Some("1".into()),
            }],
        }],
        libraries: Vec::new(),
        unclassified: 0,
        complete: true,
    };
    db::reconcile_roots(&core.db, &catalog, None, &core.games)?;
    core.reload()?;
    Ok(db::steam_id("42").unwrap())
}

fn files(core: &mut Core, install: Uuid) -> Result<PatchTicket> {
    core.ui
        .start(&core.paths.bin, Role::Files, &core.theme, &core.status)?;
    activate(core, Role::Files, Role::Files.task())?;
    file_ticket(core, install)
}

pub(crate) fn file_ticket(core: &mut Core, install: Uuid) -> Result<PatchTicket> {
    let epoch = core.ui.epoch(Role::Files).unwrap();
    let path = core.paths.home.join("sources");
    fs::create_dir_all(path.join("Source"))?;
    let request = BrowseRequest {
        path: path.clone(),
        browser: 7,
        serial: 12,
        ..Default::default()
    };
    let snapshot = wdeck_browse::scan(&request, &path, &path, None, || true).unwrap();
    let listing = snapshot.page(&request);
    let proof = PickPage::from_snapshot(&listing, &snapshot).unwrap();
    let check = proof.choice(FileChoice::Row(0)).unwrap();
    core.local_sources.files(epoch, &request);
    core.local_sources
        .listed(Role::Files, epoch, &listing, proof);
    core.begin_file_patch(7, 12, 0, check)?;
    let first = core.patch_picker_ticket(Role::Files).unwrap();
    let query = PatchQuery {
        text: "示例".into(),
        ..Default::default()
    };
    core.patch_action(first, PatchAction::Query(query))?;
    let pending = core.patch_picker_ticket(Role::Files).unwrap();
    assert_ne!(first, pending);
    core.patch_games_ready(first, Err(anyhow::anyhow!("迟到的查询")))?;
    assert_eq!(core.patch_picker_ticket(Role::Files), Some(pending));
    core.patch_games_ready(
        pending,
        Ok(Games {
            start: 98,
            total: 99,
            games: vec![(
                install,
                PatchGame {
                    id: install.to_string(),
                    name: "示例".into(),
                    ..Default::default()
                },
            )],
        }),
    )?;
    let ready = core.patch_picker_ticket(Role::Files).unwrap();
    core.patch_action(pending, PatchAction::Select(98))?;
    core.patch_action(ready, PatchAction::Select(0))?;
    assert!(!core.patches.has_draft(install));
    Ok(ready)
}

#[test]
#[ignore = "requires isolated Xvfb and built Home and Files"]
fn storage_actor_patch_handoff_retries_preserve_the_entry_and_existing_game_stack() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let tmp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(tmp.path())?, false, tx, updates)?;
    let install = game(&mut core)?;
    let game = install.to_string();
    activate(&mut core, Role::Home, Role::Home.task())?;
    core.game_action(&game, GameAction::Details)?;
    let owner = present_actor(&mut core, GAME)?;
    let details = View::Game(game.clone(), crate::pages::GameTab::Install);
    assert!(core.pages.tool_top(GAME, &owner, &details));
    core.open_game_patch(install)?;
    let local = core.patches.drafts[&install].ticket.request;
    assert!(core
        .pages
        .tool_top(GAME, &owner, &View::Patch(install, local)));
    assert_eq!(
        core.patches.drafts[&install].task.as_deref(),
        Some(owner.as_str())
    );
    core.patch_back(install, local)?;
    assert!(!core.patches.has_draft(install));
    assert!(core.pages.tool_top(GAME, &owner, &details));
    assert!(core.waiting.is_none());
    let ticket = files(&mut core, install)?;
    core.patch_action(ticket, PatchAction::Select(98))?;
    let aborted = core.patches.drafts[&install].ticket.request;
    assert!(core.patches.drafts[&install].task.is_none());
    assert!(!core.patch_jobs.has_work());
    core.abandon_management_entry(Role::Files.task())?;
    assert!(!core.patches.has_draft(install));
    assert!(core.pages.tool_top(GAME, &owner, &details));
    activate(&mut core, Role::Files, Role::Files.task())?;
    let retry = core.patch_picker_ticket(Role::Files).unwrap();
    assert_ne!(retry, ticket);
    core.patch_action(retry, PatchAction::Select(98))?;
    assert_eq!(present_actor(&mut core, GAME)?, owner);
    assert!(core.patch_picker_ticket(Role::Files).is_none());
    let request = core.patches.drafts[&install].ticket.request;
    assert_ne!(request, aborted);
    assert_eq!(
        core.patches.drafts[&install].task.as_deref(),
        Some(owner.as_str())
    );
    // Opening management or the patch menu must return to this same wizard,
    // even if the original catalog entry is no longer ready.
    activate(&mut core, Role::Home, Role::Home.task())?;
    core.game_action(&game, GameAction::Menu)?;
    let menu = core.pages.view(Role::Home);
    assert_eq!(menu, Some(View::GameMenu(game.clone())));
    core.pop(Role::Home)?;
    core.game_action(&game, GameAction::Settings)?;
    assert_eq!(present_actor(&mut core, GAME)?, owner);
    core.patch_focus_changed()?;
    assert_eq!(core.patches.drafts[&install].ticket.request, request);
    // This is only a catalog row, deliberately not a usable Steam root.
    assert!(matches!(
        core.patches.drafts[&install].screen,
        Screen::Finished
    ));
    core.patch_back(install, aborted)?;
    assert!(core.waiting.is_none());
    core.patch_back(install, request)?;
    assert_eq!(core.waiting.as_ref().unwrap().0, Role::Files);
    assert!(core.patches.has_draft(install));
    core.abandon_management_entry(&owner)?;
    activate(&mut core, GAME, &owner)?;
    assert!(core
        .pages
        .tool_top(GAME, &owner, &View::Patch(install, request)));
    core.patch_back(install, request)?;
    activate(&mut core, Role::Files, Role::Files.task())?;
    core.finish_app_return(Role::Files.task())?;
    assert!(!core.patches.has_draft(install));
    assert!(core.pages.tool_top(GAME, &owner, &details));
    assert_eq!(
        core.management.by_install(GAME, install),
        Some(owner.as_str())
    );
    Ok(())
}

#[test]
#[ignore = "requires isolated Xvfb and built Home and Files"]
fn storage_actor_patch_background_results_return_after_the_caller_is_gone() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    for cancelled in [true, false] {
        let tmp = tempfile::tempdir()?;
        let (tx, _signals) = crossbeam_channel::unbounded();
        let (updates, _clients) = crossbeam_channel::unbounded();
        let mut core = Core::create(pages::fixture_paths(tmp.path())?, false, tx, updates)?;
        let install = game(&mut core)?;
        let ticket = files(&mut core, install)?;
        core.patch_action(ticket, PatchAction::Select(98))?;
        let task = present_actor(&mut core, GAME)?;
        let job = Uuid::new_v4();
        core.with_patch(install, |_, draft| {
            draft.step(Screen::Installing(job));
            Ok(Next::Show)
        })?;
        let old = core.game_permit_for_test().revision;
        core.retire_client(Role::Files);
        core.focus.retire_input();
        activate(&mut core, Role::Home, Role::Home.task())?;
        let cancel = wdeck_storage::Cancellation::default();
        if cancelled {
            cancel.cancel();
        }
        core.patch_job_event(JobEvent::Finished(
            job,
            crate::patch_jobs::Outcome {
                install,
                done: Some(Default::default()),
                result: cancel.check(),
                review: false,
            },
        ))?;
        assert_eq!(core.owner_task().as_deref(), Some(Role::Home.task()));
        activate(&mut core, GAME, &task)?;
        let page = core.game_permit_for_test();
        assert_eq!(page.id, "patch.result");
        assert_eq!(page.error.contains("已取消"), cancelled);
        let current = page.revision;
        core.field(GAME, old, "back", String::new())?;
        assert!(core.waiting.is_none());
        core.field(GAME, current, "back", String::new())?;
        present_actor(&mut core, Role::Home)?;
        assert!(!core.patches.has_draft(install));
        assert!(core.management.by_install(GAME, install).is_none());
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated Xvfb and built Home"]
fn storage_actor_patch_game_entry_retires_its_root_and_revokes_old_passwords() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let tmp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(tmp.path())?, false, tx, updates)?;
    let install = game(&mut core)?;
    activate(&mut core, Role::Home, Role::Home.task())?;
    core.game_action(&install.to_string(), GameAction::Patch)?;
    let owner = present_actor(&mut core, GAME)?;
    let request = core.patches.drafts[&install].ticket.request;
    let password = "patch.password";
    let preview = Uuid::new_v4();
    core.with_patch(install, |_, d| {
        d.step(Screen::Previewing(preview));
        Ok(Next::Show)
    })?;
    let invalid = SessionPassword::new(String::new()).err().unwrap();
    core.patch_job_event(JobEvent::Previewed(preview, Err(invalid)))?;
    let before = core.game_permit_for_test().clone();
    assert_eq!(before.id, "patch.password");
    assert!(before.field("patch.install").is_none());
    assert!(core.game_editor_allowed(before.revision, password));
    assert!(!core.game_editor_allowed(before.revision, "args"));
    assert!(!before.accepts(before.revision, password, &"a".repeat(509)));
    let stale = Uuid::new_v4();
    core.with_patch(install, |_, d| {
        d.encrypted = true;
        d.step(Screen::Scanning(stale));
        Ok(Next::Show)
    })?;
    assert!(!core.game_editor_allowed(before.revision, password));
    core.focus.retire_input();
    core.patch_focus_changed()?;
    assert!(matches!(
        core.patches.drafts[&install].screen,
        Screen::Password
    ));
    assert!(!core.patches.drafts[&install].encrypted);
    core.patch_job_event(JobEvent::Scanned(stale, Err(anyhow::anyhow!("stale"))))?;
    activate(&mut core, GAME, &owner)?;
    let restored = core.game_permit_for_test().clone();
    assert_ne!(restored.revision, before.revision);
    assert!(!core.game_editor_allowed(before.revision, password));
    assert!(core.game_editor_allowed(restored.revision, password));
    assert!(restored.field(password).unwrap().value.is_empty());
    core.field(GAME, before.revision, password, "discard".into())?;
    assert_eq!(core.game_permit_for_test(), &restored);
    core.with_patch(install, |_, d| {
        d.step(Screen::Source);
        Ok(Next::Show)
    })?;
    let ticket = core.patch_picker_ticket(GAME).unwrap();
    core.patch_action(ticket, PatchAction::Cancel)?;
    assert!(core
        .pages
        .tool_top(GAME, &owner, &View::Patch(install, request)));
    present_actor(&mut core, Role::Home)?;
    assert!(!core.patches.has_draft(install));
    assert!(core.management.by_install(GAME, install).is_none());
    assert!(core.management_cards().next().is_none());
    Ok(())
}

#[test]
#[ignore = "requires isolated Xvfb and built Home"]
fn storage_actor_patch_failed_page_retries_the_bound_directory_and_cursor() -> Result<()> {
    fn settle(core: &mut Core) -> Result<()> {
        while core.patch_picker.reading() {
            let reply = core
                .patch_picker
                .reports
                .recv_timeout(Duration::from_secs(5))?;
            core.patch_query_result(reply)?;
        }
        Ok(())
    }
    fn picker(core: &Core) -> &PatchPicker {
        core.game_permit_for_test().patch.as_deref().unwrap()
    }
    fn fail_page(core: &mut Core, cursor: usize) -> Result<PatchTicket> {
        let ticket = picker(core).ticket;
        core.patch_action(ticket, PatchAction::Page(cursor))?;
        core.patch_rows_ready(ticket, Err(anyhow::anyhow!("临时读取失败")))?;
        let failed = picker(core).ticket;
        assert_eq!(picker(core).note, "临时读取失败");
        core.patch_action(failed, PatchAction::Current)?;
        core.patch_action(failed, PatchAction::Open(0))?;
        assert_eq!(picker(core).ticket, failed);
        Ok(failed)
    }

    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let tmp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(pages::fixture_paths(tmp.path())?, false, tx, updates)?;
    let install = game(&mut core)?;
    activate(&mut core, Role::Home, Role::Home.task())?;
    core.game_action(&install.to_string(), GameAction::Patch)?;
    present_actor(&mut core, GAME)?;
    let path = tmp.path().join("Existing");
    fs::create_dir(&path)?;
    for i in 0..120 {
        fs::create_dir(path.join(format!("Folder{i:03}")))?;
    }
    core.with_patch(install, |core, draft| {
        draft.step(Screen::Source);
        draft.list(
            core,
            Location {
                path: path.clone(),
                check: None,
            },
            0,
        )
    })?;
    settle(&mut core)?;
    assert_eq!(picker(&core).total, 120);
    let failed = fail_page(&mut core, 119)?;
    core.patch_action(failed, PatchAction::Hidden(false))?;
    assert_ne!(picker(&core).ticket, failed);
    settle(&mut core)?;
    let page = picker(&core);
    assert_eq!((page.total, page.cursor), (120, 119));
    assert!(page.start > 0 && page.subtitle.ends_with("Existing"));

    // Neither a page turn nor a retry may accept a replaced directory.
    let ticket = page.ticket;
    fs::rename(&path, tmp.path().join("Previous"))?;
    fs::create_dir(&path)?;
    fs::create_dir(path.join("Replacement"))?;
    core.patch_action(ticket, PatchAction::Page(0))?;
    settle(&mut core)?;
    let failed = picker(&core).ticket;
    assert!(picker(&core).note.contains("改变"));
    assert_eq!(picker(&core).total, 0);
    core.patch_action(failed, PatchAction::Hidden(false))?;
    settle(&mut core)?;
    let page = picker(&core);
    assert!(page.subtitle.ends_with("Existing"));
    assert!(page.note.contains("变化") || page.note.contains("改变"));
    assert!(
        matches!(&page.content, PatchContent::Rows { rows, current: false, .. } if rows.is_empty())
    );
    Ok(())
}
