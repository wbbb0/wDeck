//! Drive the real actor, page permits and isolated filesystem under Xvfb.
use super::*;
use std::os::unix::fs::PermissionsExt;
use wdeck_storage::{self as storage, ImportMode, ImportPlan, RootIdentity};
use wdeck_workflow::{Installation, ManagedRoot};

pub(super) fn publish(core: &mut Core) -> Result<db::Record> {
    publish_named(core, "Fixture")
}

fn publish_named(core: &mut Core, name: &str) -> Result<db::Record> {
    publish_local(core, name, ImportMode::Copy)
}

fn publish_local(core: &mut Core, name: &str, mode: ImportMode) -> Result<db::Record> {
    let source = core.paths.home.join("Downloads").join(name);
    let library = core.workflow.root().to_owned();
    fs::create_dir_all(&source)?;
    let entry = source.join("launch");
    fs::write(&entry, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o700))?;
    let job = storage::create(
        &core.db,
        &ImportPlan {
            source,
            library_root: (mode == ImportMode::Copy).then(|| library.clone()),
            destination: None,
            mode,
        },
    )?;
    let prepared = storage::prepare(&job, &Default::default(), &Default::default())?;
    storage::record_prepared(&core.db, job.id, &prepared)?;
    if mode == ImportMode::Copy {
        storage::set_destination(&core.db, job.id, &storage::game_destination("VN", name)?)?;
    }
    storage::publish(&core.db, job.id, |tx, published| {
        db::register_workflow(
            tx,
            &Installation {
                native_id: None,
                id: job.id,
                name: "测试游戏".into(),
                developer: String::new(),
                category: "VN".into(),
                details: Default::default(),
                root: published.path.clone(),
                entry: "launch".into(),
                origin: Some(published.origin.clone()),
                position_version: 0,
                managed: if mode == ImportMode::Copy {
                    Some(ManagedRoot {
                        root: library.clone(),
                        origin: RootIdentity::capture(&library)?,
                    })
                } else {
                    None
                },
                runner: Runner::Native,
                art: Default::default(),
                vndb_work: None,
                vndb_release: None,
            },
            None,
        )
    })?;
    core.reload()?;
    core.game(&job.id.to_string())
}

const HOME: Role = Role::Home;
const WAIT: Duration = Duration::from_secs(20);

fn scan(core: &mut Core) -> Result<()> {
    loop {
        let report = core.disk.scan.recv_timeout(WAIT)?;
        let finished = report.finished;
        core.disk_report(Some(report))?;
        if finished {
            return Ok(());
        }
    }
}

fn finish(core: &mut Core) -> Result<()> {
    for _ in 0..4 {
        if !core.disk.busy() {
            return Ok(());
        }
        let event = core.disk.work.recv_timeout(WAIT)?;
        core.disk_completion(Some(event))?;
    }
    anyhow::bail!("operation did not finish")
}

fn actor_paths(temp: &tempfile::TempDir) -> Result<Paths> {
    fixture_paths(temp.path())
}

#[test]
fn storage_saves_steam_and_updates_cannot_borrow_each_others_grants() {
    let mut pages = Pages::default();
    let roles = [HOME, SETTINGS, SAVES, STEAM_LIST, STORAGE, UPDATES];
    let id = uuid::Uuid::new_v4();
    for (owner, view) in [
        (HOME, View::Hidden),
        (SAVES, View::Saves(id.to_string())),
        (STORAGE, View::Storage),
        (STORAGE, View::Legacy),
        (STORAGE, View::Disk(disk::Screen::Overview)),
        (STORAGE, View::LibraryTransfer(id)),
        (STEAM_LIST, View::SteamList),
        (UPDATES, View::Updates(updater::Screen::Hub)),
    ] {
        for role in roles {
            pages.stacks.insert(role, vec![view.clone()]);
            let wire = pages.grant(
                role,
                view.clone(),
                Page::new("fixture", "操作").fields([Field::new("apply", "确定")]),
            );
            assert_eq!(
                pages.authorize(role, wire.revision, "apply", "").is_some(),
                role == owner
            );
        }
    }
}

#[test]
fn hidden_rows_stay_inert_until_the_home_frame_commits() {
    let mut pages = Pages::default();
    pages.stacks.insert(HOME, vec![View::Hidden]);
    let wire = pages.grant(
        HOME,
        View::Hidden,
        Page::new("hidden", "已隐藏的游戏").fields([Field::new("unhide:id", "恢复").action()]),
    );
    pages.hidden_candidate = Some(42);
    assert!(pages
        .authorize(HOME, wire.revision, "unhide:id", "")
        .is_none());
    pages.hidden_candidate = None;
    assert!(pages
        .authorize(HOME, wire.revision, "unhide:id", "")
        .is_some());
}

#[test]
fn save_field_grants_are_exclusive_to_the_bound_form_and_revision() {
    let mut pages = Pages::default();
    let path = "manual-path";
    let mut old = Vec::new();
    for (role, id) in [
        (HOME, "a"),
        (Role::Shell, "a"),
        (SAVES, "a"),
        (SAVES, "b"),
        (SAVES, "a"),
    ] {
        let view = View::Saves(id.into());
        pages.stacks.insert(role, vec![view.clone()]);
        let form = Page::new(format!("saves:{id}"), "存档")
            .fields([Field::new(path, "路径").edit(1024).keep_edit()]);
        let fresh = pages.grant(role, view.clone(), form);
        assert_eq!(
            pages
                .authorize(role, fresh.revision, path, "save")
                .is_some(),
            role == SAVES
        );
        assert!(pages
            .authorize(role, fresh.revision, path, &"a".repeat(1025))
            .is_none());
        for revision in &old {
            assert!(pages.authorize(role, *revision, path, "old").is_none());
        }
        old.push(fresh.revision);
        for field in [
            Field::new(path, "路径").edit(1024).off(true),
            Field::new(path, "路径").readonly(),
        ] {
            let page = Page::new("disabled", "存档").fields([field]);
            let grant = pages.grant(role, view.clone(), page);
            assert!(pages
                .authorize(role, grant.revision, path, "save")
                .is_none());
        }
    }
}

fn enter_saves(core: &mut Core, game: &db::Record) -> Result<String> {
    core.game_action(&game.id(), GameAction::Saves)?;
    let task = present_actor(core, SAVES)?;
    assert_eq!(core.management_install(SAVES), Some(game.install.id));
    assert_eq!(core.pages.view(SAVES), Some(View::Saves(game.id())));
    assert!(core.pages.view(HOME).is_none());
    Ok(task)
}

fn save_page(core: &Core) -> &Page {
    &core.pages.permits[&SAVES].wire
}

fn save_press(core: &mut Core, key: &str) -> Result<()> {
    let page = save_page(core);
    assert!(
        page.accepts(page.revision, key, ""),
        "missing {key} on {}",
        page.id
    );
    core.field(SAVES, page.revision, key, String::new())
}

fn finish_archive(core: &mut Core) -> Result<()> {
    let event = core.archives.events().recv_timeout(WAIT)?;
    let outputs = core.archives.handle(&core.db, event)?;
    core.save_result(outputs)
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_archive_replies_follow_the_install_and_generation() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    let first = publish(&mut core)?;
    let second = publish_named(&mut core, "Second")?;
    fs::create_dir(first.install.root.join("save"))?;
    fs::write(first.install.root.join("save/slot"), b"fixture save")?;
    let a = enter_saves(&mut core, &first)?;
    finish_archive(&mut core)?;
    let revision = save_page(&core).revision;
    core.field(HOME, revision, "manual-path", "wrong".into())?;
    assert_eq!(save_page(&core).revision, revision);
    assert!(core.push(HOME, View::Saves(first.id())).is_err());
    assert!(core.push(SAVES, View::Saves(second.id())).is_err());
    // A rejected entry never reached the host. Its current field grant must
    // still work without a replay, and still belong to the first installation.
    assert_eq!(core.pages.view(SAVES), Some(View::Saves(first.id())));
    assert_eq!(core.pages.management_task(SAVES), Some(a.as_str()));
    assert_eq!(
        core.pages.permits.get(&SAVES).map(|p| p.wire.revision),
        Some(revision)
    );
    core.field(SAVES, revision, "manual-path", "save".into())?;
    assert_eq!(save_page(&core).field("manual-path").unwrap().value, "save");
    save_press(&mut core, "manual-add")?;
    save_press(&mut core, "exchange-open")?;
    save_press(&mut core, "exchange-export")?;
    let ticket = core
        .file_requests
        .last_pick()
        .context("missing archive ticket")?;
    let first_owner = core.archives.view_ref(first.install.id).unwrap();
    let b = enter_saves(&mut core, &second)?;
    assert_ne!(a, b);
    finish_archive(&mut core)?;
    let before = save_page(&core).revision;
    let epoch = core.focus.epoch;
    core.field(SAVES, revision, "manual-path", "wrong".into())?;
    core.archive_selection(ticket, None)?;
    assert_eq!(core.focus.epoch, epoch);
    assert_eq!(save_page(&core).revision, before);
    assert_eq!(core.pages.view(SAVES), Some(View::Saves(second.id())));
    assert!(core.archives.picker_owner(ticket).is_none());
    assert_eq!(enter_saves(&mut core, &first)?, a);
    assert_eq!(core.archives.view_ref(first.install.id), Some(first_owner));
    assert!(save_page(&core).field("exchange-export").is_some());
    core.back(SAVES)?;
    let close = core.archives.back(first_owner);
    core.close_management(&a)?;
    let reopened = enter_saves(&mut core, &first)?;
    assert_ne!(reopened, a);
    assert_ne!(core.archives.view_ref(first.install.id), Some(first_owner));
    core.save_result(close)?;
    core.archive_selection(ticket, None)?;
    assert_eq!(core.pages.view(SAVES), Some(View::Saves(first.id())));
    finish_archive(&mut core)?;
    save_press(&mut core, "clear-saves")?;
    finish_archive(&mut core)?;
    assert!(core.archives.busy_for_repair(first.install.id));
    let approval = save_page(&core).revision;
    assert_eq!(enter_saves(&mut core, &second)?, b);
    assert!(!core.archives.busy_for_repair(second.install.id));
    assert!(core.archives.busy_for_repair(first.install.id));
    core.field(SAVES, approval, "change-confirm", String::new())?;
    assert_eq!(enter_saves(&mut core, &first)?, reopened);
    assert!(save_page(&core).field("change-confirm").is_some());
    core.field(SAVES, approval, "change-confirm", String::new())?;
    assert!(!core.archives.busy());
    core.close_management(&b)?;
    assert!(core.archives.view_ref(second.install.id).is_none());
    assert!(core.archives.busy_for_repair(first.install.id));
    core.lost_management(SAVES)?;
    assert!(!core.archives.busy_for_repair(first.install.id));
    assert!(first.install.root.join("save/slot").is_file());
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_save_file_requests_are_bound_to_the_requesting_instance() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    let first = publish(&mut core)?;
    let second = publish_named(&mut core, "Second")?;
    let mut offers = Vec::new();
    let mut owners = Vec::new();
    for (game, browser, key) in [
        (&first, 8, "exchange-export"),
        (&second, 9, "exchange-import"),
    ] {
        owners.push(enter_saves(&mut core, game)?);
        finish_archive(&mut core)?;
        save_press(&mut core, "exchange-open")?;
        save_press(&mut core, key)?;
        let events = core.file_requests.offer(70);
        let [Event::FileRequest {
            request,
            purpose: FilePurpose::Pick(pick),
            ..
        }] = events.as_slice()
        else {
            anyhow::bail!("missing Saves request");
        };
        let owner = core.archives.view_ref(game.install.id).unwrap();
        assert_eq!(core.archives.picker_owner(*pick), Some(owner));
        offers.push((*request, *pick, owner));
        core.file_tab_lifecycle(
            70,
            FileTabCommand::Opened {
                request: *request,
                browser,
            },
        )?;
    }
    let (a, first_pick, first_owner) = offers[0];
    let (b, second_pick, second_owner) = offers[1];
    assert!(matches!(first_pick, Pick::LocalDirectory(_)));
    assert!(matches!(second_pick, Pick::LocalFile(_)));
    core.finish_file_request(70, 0, a, 9, 0, None)?;
    core.finish_file_request(69, 0, b, 9, 0, None)?;
    assert_eq!(core.archives.picker_owner(first_pick), Some(first_owner));
    assert_eq!(core.archives.picker_owner(second_pick), Some(second_owner));
    core.finish_file_request(70, 0, b, 9, 0, None)?;
    assert!(core.archives.picker_owner(second_pick).is_none());
    assert_eq!(core.archives.picker_owner(first_pick), Some(first_owner));
    assert!(save_page(&core).field("exchange-import").is_some());
    assert_eq!(core.waiting.as_ref().map(|w| &w.1), Some(&owners[1]));
    let revision = save_page(&core).revision;
    core.file_tab_lifecycle(70, FileTabCommand::Current { browser: Some(8) })?;
    core.finish_file_request(70, 0, b, 9, 0, None)?;
    core.finish_file_request(70, 0, a, 8, 0, None)?;
    assert!(core.archives.picker_owner(first_pick).is_none());
    assert_eq!(save_page(&core).revision, revision);
    assert!(core
        .archives
        .page(first.install.id)
        .unwrap()
        .field("exchange-export")
        .is_some());
    assert_eq!(core.waiting.as_ref().map(|w| &w.1), Some(&owners[0]));
    assert_eq!(core.pages.management_task(SAVES), Some(owners[1].as_str()));
    present_actor(&mut core, SAVES)?;
    assert_eq!(core.pages.management_task(SAVES), Some(owners[0].as_str()));
    assert_eq!(core.pages.archive, Some(first_owner));
    assert!(save_page(&core).field("exchange-export").is_some());
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_repair_read_survives_cover_but_approval_does_not() -> Result<()> {
    fn page(core: &Core) -> &Page {
        &core.pages.permits[&GAME].wire
    }
    fn press(core: &mut Core, key: &str) -> Result<()> {
        let page = page(core);
        assert!(
            page.accepts(page.revision, key, ""),
            "missing {key} on {}",
            page.id
        );
        core.field(GAME, page.revision, key, String::new())
    }
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    let first = publish(&mut core)?;
    let second = publish_named(&mut core, "Second")?;
    let replacement = first.install.root.join("other");
    fs::copy(first.install.root.join("launch"), &replacement)?;
    core.game_action(&first.id(), GameAction::Details)?;
    let first_task = present_actor(&mut core, GAME)?;
    press(&mut core, "repair-entry")?;
    let a = core.pages.view(GAME);
    // Delegating to Files must leave the committed Game task and its
    // repair draft alive. A cancellation should resume that exact step.
    press(&mut core, "choose")?;
    assert_eq!(core.management.role(&first_task), Some(GAME));
    assert_eq!(core.pages.management_task(GAME), Some(first_task.as_str()));
    let events = core.file_requests.offer(70);
    let [Event::FileRequest {
        request,
        purpose: FilePurpose::Pick(cancelled),
        path,
    }] = events.as_slice()
    else {
        anyhow::bail!("missing initial repair request");
    };
    assert!(matches!(cancelled, Pick::RepairEntry(_)));
    assert_eq!(path, &first.install.root);
    core.file_tab_lifecycle(
        70,
        FileTabCommand::Opened {
            request: *request,
            browser: 8,
        },
    )?;
    core.finish_file_request(70, 0, *request, 8, 0, None)?;
    assert!(core.repair_picker_owner(*cancelled).is_none());
    assert_eq!(present_actor(&mut core, GAME)?, first_task);
    assert_eq!(core.pages.view(GAME), a);

    let old_revision = page(&core).revision;
    press(&mut core, "choose")?;
    let ticket = core
        .file_requests
        .last_pick()
        .context("missing repair ticket")?;
    assert_ne!(ticket, *cancelled);
    let (draft, install) = core.repair_picker_owner(ticket).context("missing draft")?;
    assert_eq!(Some(View::Repair(draft)), a);
    assert_eq!(install, first.install.id);
    core.game_action(&second.id(), GameAction::Details)?;
    let second_task = present_actor(&mut core, GAME)?;
    assert_ne!(first_task, second_task);
    assert!(core
        .start_repair(GAME, first.clone(), repair::Kind::Entry)
        .is_err());
    press(&mut core, "repair-entry")?;
    let b = core.pages.view(GAME);
    assert_ne!(a, b);
    let Some(View::Repair(a_id)) = a else {
        anyhow::bail!("missing first repair draft");
    };
    let Some(View::Repair(b_id)) = b else {
        anyhow::bail!("missing second repair draft");
    };
    core.field(GAME, old_revision, "choose", String::new())?;
    assert_eq!(core.pages.view(GAME), b);
    assert_eq!(core.file_requests.last_pick(), Some(ticket));
    assert_eq!(
        core.repair_picker_owner(ticket),
        Some((a_id, first.install.id))
    );
    core.repair_selection(
        a_id,
        ticket,
        Some(PickedPath {
            entry_hint: None,
            path: replacement,
            directory: false,
        }),
    )?;
    assert!(core.repairing(first.install.id));
    assert!(!core.repairing(second.install.id));
    assert!(core.repair_picker_owner(ticket).is_none());
    assert!(!core.archive_available(&first.id())?);
    press(&mut core, "choose")?;
    let other = core
        .file_requests
        .last_pick()
        .context("missing other repair ticket")?;
    core.repair_selection(
        b_id,
        other,
        Some(PickedPath {
            entry_hint: None,
            path: second.install.root.join("other"),
            directory: false,
        }),
    )?;
    assert!(
        page(&core).field("check").is_some(),
        "busy slot lost the second selection"
    );
    let result = core.repair.receive.recv_timeout(WAIT)?;
    core.repair_complete(result)?;
    assert_eq!(core.pages.view(GAME), b);
    assert!(core.repairing(first.install.id));
    assert!(page(&core).field("check").is_some());
    core.go(&first_task)?;
    assert_eq!(present_actor(&mut core, GAME)?, first_task);
    assert_eq!(core.pages.view(GAME), a);
    assert_eq!(core.pages.views_mut(GAME).count(), 2);
    press(&mut core, "apply")?;
    core.go(&second_task)?;
    assert_eq!(present_actor(&mut core, GAME)?, second_task);
    assert_eq!(core.pages.view(GAME), b);
    core.go(&first_task)?;
    assert_eq!(present_actor(&mut core, GAME)?, first_task);
    assert_eq!(core.pages.view(GAME), a);
    assert!(core.repairing(first.install.id));
    let result = core.repair.receive.recv_timeout(WAIT)?;
    core.repair_complete(result)?;
    assert!(!core.repairing(first.install.id));
    assert_eq!(db::get(&core.db, &first.id())?, Some(first));
    assert!(page(&core).field("apply").is_none());
    press(&mut core, "choose")?;
    let ticket = core
        .file_requests
        .last_pick()
        .context("missing second ticket")?;
    core.close_file_provider()?;
    assert!(core.repair_picker_owner(ticket).is_none());
    core.repair_selection(a_id, ticket, None)?;
    assert!(core.file_requests.last_pick().is_none());
    assert_eq!(core.pages.view(GAME), a);
    // Losing a management host retires both its active and parked drafts.
    core.lost_management(GAME)?;
    assert!(core.pages.view(GAME).is_none());
    assert!(core.repair_install(GAME, a_id).is_none());
    assert!(core.repair_install(GAME, b_id).is_none());

    core.go("home")?;
    present_actor(&mut core, HOME)?;
    core.open(HOME, Route::Layouts)?;
    present_actor(&mut core, LAYOUTS)?;
    core.forget_page_client(HOME)?;
    assert_eq!(core.pages.view(LAYOUTS), Some(View::Layout(None)));
    core.push(HOME, View::Power)?;
    core.lost_management(LAYOUTS)?;
    assert!(core.pages.view(LAYOUTS).is_none());
    assert_eq!(core.pages.view(HOME), Some(View::Power));
    Ok(())
}

fn storage_page(core: &Core) -> &Page {
    &core.pages.permits[&STORAGE].wire
}

fn storage_press(core: &mut Core, key: &str) -> Result<()> {
    let p = storage_page(core);
    assert!(
        p.accepts(p.revision, key, ""),
        "missing {key} on {}: {}",
        p.id,
        p.error
    );
    core.field(STORAGE, p.revision, key, String::new())
}

#[test]
fn storage_editor_requires_the_current_plain_transfer_name_permit() {
    let mut pages = Pages::default();
    let view = View::LibraryTransfer(uuid::Uuid::new_v4());
    pages.stacks.insert(STORAGE, vec![view.clone()]);
    let grant = |pages: &mut Pages, field| {
        pages
            .grant(
                STORAGE,
                view.clone(),
                Page::new("transfer", "").fields([field]),
            )
            .revision
    };
    let name = || Field::new("transfer-name", "游戏文件夹名");
    let first = grant(&mut pages, name().edit(180));
    assert!(pages.storage_editor_allowed(first, "transfer-name"));
    assert!(!pages.storage_editor_allowed(first, "other"));
    for field in [
        name().password(),
        name().edit(181),
        name().edit(180).off(true),
    ] {
        let revision = grant(&mut pages, field);
        assert!(!pages.storage_editor_allowed(revision, "transfer-name"));
        assert!(!pages.storage_editor_allowed(first, "transfer-name"));
    }
    let revision = grant(&mut pages, name().edit(180));
    pages.stacks.get_mut(&STORAGE).unwrap().push(View::Storage);
    assert!(!pages.storage_editor_allowed(revision, "transfer-name"));
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_root_back_waits_for_home_and_retires_only_its_instance() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    present_actor(&mut core, HOME)?;
    core.open(HOME, Route::System)?;
    let settings = present_actor(&mut core, SETTINGS)?;
    let back = |core: &mut Core| -> Result<()> {
        let revision = core.pages.permits[&SETTINGS].wire.revision;
        core.back(SETTINGS)?;
        core.settings_return(revision, None)
    };
    core.push(SETTINGS, View::Theme)?;
    back(&mut core)?;
    assert!(core.waiting.is_none(), "a nested route is not an app exit");
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.back(SETTINGS)?;
    core.settings_return(revision, SettingsRoute::Theme.parent())?;
    assert_eq!(
        core.pages.view(SETTINGS),
        Some(View::System(SettingsCategory::Appearance))
    );
    core.return_from_management(SETTINGS)?;
    present_actor(&mut core, HOME)?;
    assert!(core.known_task(&settings), "business return isn't Back");
    core.go(&settings)?;
    present_actor(&mut core, SETTINGS)?;
    back(&mut core)?;
    assert!(core.known_task(&settings));
    // Failed Home presentation, then an ordinary Home shortcut. Neither
    // consumes the instance nor leaves a pending close for a later handoff.
    core.abandon_management_entry("")?;
    core.go(&settings)?;
    present_actor(&mut core, SETTINGS)?;
    core.go("home")?;
    present_actor(&mut core, HOME)?;
    assert!(core.known_task(&settings));
    core.go(&settings)?;
    present_actor(&mut core, SETTINGS)?;
    back(&mut core)?;
    assert!(core.known_task(&settings));
    present_actor(&mut core, HOME)?;
    assert!(!core.known_task(&settings));
    assert!(core.pages.view(SETTINGS).is_none());
    assert!(!core.focus.history.contains(&settings));
    assert!(!core.management_cards().any(|card| card.id == settings));

    let first = publish_named(&mut core, "First")?;
    let second = publish_named(&mut core, "Second")?;
    let a = enter_saves(&mut core, &first)?;
    core.go("home")?;
    present_actor(&mut core, HOME)?;
    let b = enter_saves(&mut core, &second)?;
    core.back(SAVES)?;
    present_actor(&mut core, HOME)?;
    assert!(core.known_task(&a));
    assert!(!core.known_task(&b));
    assert_eq!(enter_saves(&mut core, &first)?, a);
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_settings_keeps_its_page_and_storage_owns_the_inventory() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    let category = View::System(SettingsCategory::Storage);
    core.open_management(ManagementKind::Settings, None, Some(category.clone()))?;
    let settings = present_actor(&mut core, SETTINGS)?;
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    let enable = core.pause_default() != db::PauseMode::Auto;
    core.field(SETTINGS, revision, "game-pause", enable.to_string())?;
    assert_eq!(core.pause_default() == db::PauseMode::Auto, enable);
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.field(SETTINGS, revision, "storage", String::new())?;
    present_actor(&mut core, STORAGE)?;
    assert_eq!(core.pages.view(SETTINGS), Some(category.clone()));
    assert!(core.pages.view(HOME).is_none());
    assert!(core.push(HOME, View::Storage).is_err());
    assert!(core.push(STORAGE, View::Hidden).is_err());
    assert!(storage_page(&core).field("game-pause").is_none());
    assert!(storage_page(&core).field("hidden").is_none());

    let mut root = storage_page(&core).clone();
    core.pages
        .tool_wire(STORAGE, &mut root, SettingsMove::Replay);
    let parent = root
        .management_navigation
        .context("storage projection")?
        .entry;
    storage_press(&mut core, "legacy")?;
    assert_eq!(core.pages.view(STORAGE), Some(View::Legacy));
    let legacy = storage_page(&core).revision;
    core.back(STORAGE)?;
    core.tool_return(STORAGE, legacy, Some(parent))?;
    assert_eq!(core.pages.view(STORAGE), Some(View::Storage));
    let root = storage_page(&core).revision;
    core.legacy_complete(1, legacy::Inventory::default())?;
    assert_eq!(storage_page(&core).revision, root);
    let id = publish(&mut core)?.id();
    let revision = storage_page(&core).revision;
    core.back(STORAGE)?;
    core.tool_return(STORAGE, revision, None)?;
    assert_eq!(present_actor(&mut core, SETTINGS)?, settings);
    assert_eq!(core.pages.view(SETTINGS), Some(category.clone()));
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.field(SETTINGS, revision, "hidden", String::new())?;
    assert!(core.pages.view(HOME).is_none(), "no early Home mutation");
    core.present_home_page()?;
    core.finish_hidden_frame(core.focus.epoch, false);
    assert!(core.pages.view(HOME).is_none());
    assert!(!core.pages.permits.contains_key(&HOME));
    assert_eq!(present_actor(&mut core, HOME)?, "home");
    assert_eq!(core.pages.view(HOME), Some(View::Hidden));
    assert_eq!(core.pages.view(STORAGE), Some(View::Storage));

    // A rescan while the sheet is open must replace its grant. A late row
    // from before the rescan cannot restore a newly hidden installation.
    let key = format!("unhide:{id}");
    let old = core.pages.permits[&HOME].wire.revision;
    db::set_hidden(&core.db, &id, true)?;
    core.reload()?;
    let hidden = &core.pages.permits[&HOME].wire;
    assert_ne!(old, hidden.revision);
    assert!(hidden.field(&key).is_some());
    let revision = hidden.revision;
    core.field(HOME, old, &key, String::new())?;
    assert!(core.game(&id)?.hidden);
    core.field(HOME, revision, &key, String::new())?;
    assert!(!core.game(&id)?.hidden);
    assert!(core.pages.permits[&HOME].wire.field(&key).is_none());

    // B resumes the Game category even while the library manager stays alive.
    core.back(HOME)?;
    assert_eq!(core.pages.view(HOME), Some(View::Hidden));
    core.abandon_management_entry("")?;
    core.go("home")?;
    present_actor(&mut core, HOME)?;
    assert_eq!(core.pages.view(HOME), Some(View::Hidden));
    core.back(HOME)?;
    assert_eq!(present_actor(&mut core, SETTINGS)?, settings);
    assert!(core.pages.view(HOME).is_none());
    assert_eq!(core.pages.view(STORAGE), Some(View::Storage));
    assert_eq!(core.pages.view(SETTINGS), Some(category));

    // A lost source is not a new application entry. Local visits keep the
    // normal Home B behavior and never inherit the obsolete return path.
    let revision = core.pages.permits[&SETTINGS].wire.revision;
    core.field(SETTINGS, revision, "hidden", String::new())?;
    present_actor(&mut core, HOME)?;
    core.lost_management(SETTINGS)?;
    core.back(HOME)?;
    assert!(core.waiting.is_none() && core.pages.view(HOME).is_none());
    core.open(HOME, Route::Hidden)?;
    assert_eq!(core.pages.view(HOME), Some(View::Hidden));
    core.back(HOME)?;
    assert!(core.waiting.is_none() && core.pages.view(HOME).is_none());
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_file_delegates_settle_independently_and_forget_a_lost_owner() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    let first = publish(&mut core)?.install.id;
    let second = publish_named(&mut core, "Second")?.install.id;
    let mut offers = Vec::new();
    for (id, browser) in [(first, 8), (second, 9)] {
        core.begin_transfer(id)?;
        present_actor(&mut core, STORAGE)?;
        storage_press(&mut core, "transfer-choose")?;
        let events = core.file_requests.offer(70);
        let [Event::FileRequest {
            request,
            purpose: FilePurpose::Pick(pick),
            ..
        }] = events.as_slice()
        else {
            anyhow::bail!("expected one new ticket");
        };
        offers.push((*request, *pick));
        core.file_tab_lifecycle(
            70,
            FileTabCommand::Opened {
                request: *request,
                browser,
            },
        )?;
    }
    let (a, a_pick) = offers[0];
    let (b, b_pick) = offers[1];
    core.finish_file_request(70, 0, a, 9, 0, None)?;
    core.finish_file_request(69, 0, b, 9, 0, None)?;
    assert!(core.transfers.picker_matches(first, a_pick));
    assert!(core.transfers.picker_matches(second, b_pick));
    core.finish_file_request(70, 0, b, 9, 0, None)?;
    assert!(!core.transfers.picker_matches(second, b_pick));
    assert!(core.transfers.picker_matches(first, a_pick));
    core.file_tab_lifecycle(70, FileTabCommand::Current { browser: Some(8) })?;
    core.finish_file_request(70, 0, b, 9, 0, None)?;
    core.finish_file_request(70, 0, a, 8, 0, None)?;
    assert!(!core.transfers.picker_matches(first, a_pick));
    assert_eq!(
        core.pages.view(STORAGE),
        Some(View::LibraryTransfer(second))
    );

    core.open(HOME, Route::Storage)?;
    present_actor(&mut core, STORAGE)?;
    assert!(core.pages.view(HOME).is_none());
    let root_revision = storage_page(&core).revision;
    core.field(HOME, root_revision, "root", String::new())?;
    assert!(core.file_requests.last_pick().is_none());
    storage_press(&mut core, "root")?;
    let root = core.workflow.root().to_owned();
    let offered = core.file_requests.offer(70);
    let [Event::FileRequest {
        request,
        purpose: FilePurpose::Pick(Pick::Root),
        ..
    }] = offered.as_slice()
    else {
        anyhow::bail!("missing library root request");
    };
    core.file_tab_lifecycle(
        70,
        FileTabCommand::Opened {
            request: *request,
            browser: 11,
        },
    )?;
    core.forget_page_client(STORAGE)?;
    assert!(core.file_requests.last_pick().is_none());
    core.finish_file_request(70, 0, *request, 11, 8, Some(FileChoice::Current))?;
    assert_eq!(core.workflow.root(), root);
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_files_retirement_revokes_the_ticket_before_window_teardown() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    let game = publish(&mut core)?;
    core.begin_transfer(game.install.id)?;
    present_actor(&mut core, STORAGE)?;
    let revision = storage_page(&core).revision;
    core.field(STORAGE, revision, "transfer-name", "Edited".into())?;
    core.abandon_storage_entry(&View::LibraryTransfer(game.install.id));
    core.render_page(STORAGE)?;
    assert_eq!(
        storage_page(&core).field("transfer-name").unwrap().value,
        "Edited"
    );
    storage_press(&mut core, "transfer-choose")?;
    let old = core
        .file_requests
        .last_pick()
        .context("missing first picker")?;
    assert!(core.transfers.picker_matches(game.install.id, old));

    // Closing the task removes input authority immediately, even when the
    // compositor must keep its last frame until the next activation.
    core.retire_files()?;
    assert!(core.remove_after.contains(&Role::Files));
    assert!(!core.transfers.picker_matches(game.install.id, old));
    assert!(!core.transfer_selected(game.install.id, old, None)?);
    assert_eq!(
        storage_page(&core).field("transfer-name").unwrap().value,
        "Edited"
    );

    // An old window finishing its transition must not sweep a new request.
    storage_press(&mut core, "transfer-choose")?;
    let next = core
        .file_requests
        .last_pick()
        .context("missing second picker")?;
    assert_ne!(old, next);
    core.retire_client(Role::Files);
    assert!(!core.remove_after.contains(&Role::Files));
    assert!(core.transfers.picker_matches(game.install.id, next));
    assert!(!core.transfer_selected(game.install.id, old, None)?);
    core.close_file_provider()?;
    assert!(!core.transfers.picker_matches(game.install.id, next));
    assert_eq!(
        storage_page(&core).field("transfer-name").unwrap().value,
        "Edited"
    );
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_uninstall_and_reassociate() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let paths = actor_paths(&temp)?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    let game = publish(&mut core)?;
    let id = game.install.id;
    let root = &game.install.root;
    fs::create_dir(root.join("save"))?;
    fs::write(root.join("save/slot"), b"fixture save")?;
    let policy = wdeck_archive_ui::Policy {
        selected: vec![wdeck_archive_ui::SaveSelection {
            base: wdeck_archive_ui::SaveBase::Game,
            relative: "save".into(),
        }],
        ..Default::default()
    };
    core.db.execute(
        "INSERT INTO archive_policy VALUES(?1,?2)",
        [game.id(), serde_json::to_string(&policy)?],
    )?;
    core.open(HOME, Route::Disk)?;
    assert!(!core.disk.active && core.pages.view(HOME).is_none());
    let storage = present_actor(&mut core, STORAGE)?;
    assert!(core.disk.active);
    core.forget_page_client(HOME)?;
    assert!(core.disk.active);
    scan(&mut core)?;
    assert_eq!(storage_page(&core).fields[0].key, "volume");
    assert!(storage_page(&core).field("free").is_none());
    storage_press(&mut core, "scope")?;
    assert!(storage_page(&core).field("free").is_some());
    storage_press(&mut core, "games")?;
    storage_press(&mut core, &format!("game:{id}"))?;
    storage_press(&mut core, "games")?;
    storage_press(&mut core, "uninstall")?;
    assert_eq!(storage_page(&core).cursor, "back");
    assert!(storage_page(&core).field("root-0").is_some());
    let stale = storage_page(&core).revision;
    storage_press(&mut core, "back")?;
    storage_press(&mut core, "uninstall")?;
    let covered = storage_page(&core).revision;
    core.cover_storage()?;
    assert!(storage_page(&core).field("yes").is_none());
    storage_press(&mut core, "uninstall")?;
    core.field(STORAGE, covered, "yes", String::new())?;
    assert!(!core.disk.busy() && root.is_dir());
    core.field(STORAGE, stale, "yes", String::new())?;
    assert!(!core.disk.busy());
    core.pending_launch.insert(game.id(), Instant::now());
    storage_press(&mut core, "yes")?;
    assert!(!core.disk.busy() && root.is_dir());
    core.pending_launch.clear();
    core.render_page(STORAGE)?;
    storage_press(&mut core, "uninstall")?;
    storage_press(&mut core, "yes")?;
    assert!(core.disk.blocks(id));
    finish(&mut core)?;
    assert!(!root.exists(), "{}", storage_page(&core).error);
    assert!(db::get(&core.db, &game.id())?.is_none());
    let store = wdeck_saves::SaveStore::open(&core.paths.saves)?;
    let snapshots = store.list(&store.lock(id)?)?;
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        snapshots[0].kind,
        wdeck_saves::SnapshotKind::BeforeUninstall
    );
    while storage_page(&core).id != "disk" {
        storage_press(&mut core, "back")?;
    }
    let new = publish(&mut core)?;
    assert_ne!(id, new.install.id);
    scan(&mut core)?;
    storage_press(&mut core, "detached")?;
    storage_press(&mut core, &format!("game:{id}"))?;
    let retained = core.pages.view(STORAGE);
    storage_press(&mut core, "saves")?;
    present_actor(&mut core, SAVES)?;
    assert_eq!(core.pages.view(SAVES), Some(View::Saves(game.id())));
    assert_ne!(save_page(&core).id, "saves.unavailable");
    core.back(SAVES)?;
    assert_eq!(present_actor(&mut core, STORAGE)?, storage);
    assert_eq!(core.pages.view(STORAGE), retained);
    storage_press(&mut core, "associate")?;
    let choose = format!("attach:{}", new.install.id);
    storage_press(&mut core, &choose)?;
    assert!(storage_page(&core).field("entry-0").is_some());
    // Returning to Storage does not complete the detached archive inspection.
    // The pending read must prevent association even without a prefix.
    assert!(core.archives.busy_for_repair(id));
    storage_press(&mut core, "yes")?;
    assert!(!core.disk.busy() && core.game(&new.id()).is_ok());
    let candidates = storage_page(&core).revision;
    finish_archive(&mut core)?;
    assert!(!core.archives.busy_for_repair(id));
    assert_eq!(storage_page(&core).revision, candidates);

    // Now exercise the worker's independent prefix check and a fresh retry.
    storage_press(&mut core, &choose)?;
    let prefix = core.paths.prefixes.join(new.id());
    fs::create_dir(&prefix)?;
    storage_press(&mut core, "yes")?;
    assert!(core.disk.blocks(id) && core.disk.blocks(new.install.id));
    finish(&mut core)?;
    assert!(core.game(&new.id()).is_ok());
    assert!(prefix.is_dir() && !storage_page(&core).error.is_empty());
    fs::remove_dir(prefix)?;
    storage_press(&mut core, &choose)?;
    storage_press(&mut core, "yes")?;
    assert!(core.disk.blocks(id) && core.disk.blocks(new.install.id));
    finish(&mut core)?;
    assert!(
        core.game(&new.id()).is_err(),
        "{}",
        storage_page(&core).error
    );
    let restored = core.game(&game.id())?;
    assert_eq!(restored.install.origin, new.install.origin);
    assert_eq!(restored.install.position_version, 1);
    assert!(root.join("launch").exists());
    assert!(!root.join("save").exists());
    assert!(db::detached(&core.db)?.is_empty());
    assert_eq!(store.list(&store.lock(id)?)?, snapshots);
    assert!(!core.disk.blocks(id));
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_external_game_routes_a_move_without_authorizing_publication() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"));
    let temp = tempfile::tempdir()?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    // Move roots are captured once at startup.
    fs::create_dir(temp.path().join("Downloads"))?;
    fs::create_dir(temp.path().join("Games"))?;
    let mut core = Core::create(actor_paths(&temp)?, false, tx, updates)?;
    let game = publish_local(&mut core, "external", ImportMode::Reference)?;
    present_actor(&mut core, HOME)?;
    core.game_action(&game.id(), GameAction::Details)?;
    present_actor(&mut core, GAME)?;
    let press = |core: &mut Core, key: &str| -> Result<()> {
        let page = core.game_permit_for_test();
        ensure!(
            page.accepts(page.revision, key, ""),
            "missing {key} on {}",
            page.id
        );
        core.field(GAME, page.revision, key, String::new())
    };
    press(&mut core, "library-transfer")?;
    assert!(core.game_permit_for_test().field("move-other").is_some());
    let stale = core.game_permit_for_test().revision;
    press(&mut core, "move-default")?;
    core.go(HOME.task())?;
    present_actor(&mut core, HOME)?;
    core.game_action(&game.id(), GameAction::Settings)?;
    present_actor(&mut core, GAME)?;
    assert!(core.pages.at_tool_root(GAME));
    assert_eq!(
        core.pages.view(GAME),
        Some(View::Game(game.id(), GameTab::Run))
    );
    core.field(GAME, stale, "move-other", String::new())?;
    press(&mut core, "step-2")?;
    let late = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(late)?;
    assert!(core.waiting.is_none());
    assert!(!core.workflow.relocating(&game.install.id));
    press(&mut core, "library-transfer")?;
    press(&mut core, "move-default")?;
    let route = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(route)?;
    assert!(core.workflow.relocating(&game.install.id));
    assert!(game.install.root.join("launch").exists());
    assert_eq!(core.game(&game.id())?.install, game.install);
    let run = core.game_page(&game, GameTab::Run);
    assert!(run.field("args").unwrap().disabled && run.accepts(run.revision, "tab-next", ""));
    let install = core.game_page(&game, GameTab::Install);
    assert!(!install.field("library-transfer").unwrap().disabled);
    assert!(install.field("repair-relocate").unwrap().disabled);
    assert!(install.field("hide").unwrap().disabled);
    Ok(())
}

#[test]
#[ignore = "needs isolated Xvfb, network namespace and a second local volume"]
fn library_transfer_actor_picker_review_and_focus() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
    let paths = actor_paths(&temp)?;
    let (tx, _signals) = crossbeam_channel::unbounded();
    let (updates, _clients) = crossbeam_channel::unbounded();
    let mut core = Core::create(paths, false, tx, updates)?;
    let original = publish(&mut core)?;
    let second = publish_named(&mut core, "Second")?;
    let target = tempfile::tempdir_in(
        std::env::var_os("WDECK_FILE_ACTIONS_TEST_VOLUME")
            .context("missing isolated test volume")?,
    )?;
    let original_root = core.workflow.root().to_owned();
    core.choose_root(target.path().to_owned())?;
    // Consume the pending startup entry before checking for late navigation.
    assert_eq!(present_actor(&mut core, HOME)?, "home");
    let home_epoch = core.focus.epoch;
    assert!(core.accepts_page_reply(HOME, home_epoch));
    assert!(core.waiting.is_none() && core.pages.view(HOME).is_none());

    // A -> B -> A can have the same focus epoch and page identity. A late
    // volume check must not navigate on behalf of the earlier visit.
    core.route_default_move(original.clone())?;
    core.open(HOME, Route::Hidden)?;
    assert_eq!(core.pages.view(HOME), Some(View::Hidden));
    core.back(HOME)?;
    assert_eq!(core.focus.epoch, home_epoch);
    assert!(core.waiting.is_none() && core.pages.view(HOME).is_none());
    let old = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(old)?;
    assert!(core.waiting.is_none() && core.pages.view(HOME).is_none());

    // Even replacing and restoring exactly the same directory invalidates
    // the comparison. Exercise both ends with a real second volume.
    for path in [original.install.root.as_path(), target.path()] {
        core.route_default_move(original.clone())?;
        let old = core.transfers.reports.recv_timeout(WAIT)?;
        assert!(matches!(
            old,
            library_transfer::Report::DefaultRoute(_, _, _, Ok(_))
        ));
        let displaced = path.with_extension("renamed");
        fs::rename(path, &displaced)?;
        fs::create_dir(path)?;
        fs::remove_dir(path)?;
        fs::rename(displaced, path)?;
        core.transfer_report(old)?;
        assert!(core.waiting.is_none());
    }
    // Changing and restoring the default root also cancels the intent.
    core.route_default_move(original.clone())?;
    let previous_root = core.transfers.reports.recv_timeout(WAIT)?;
    core.choose_root(original_root.clone())?;
    core.choose_root(target.path().to_owned())?;
    core.transfer_report(previous_root)?;
    assert!(core.waiting.is_none());
    core.choose_root(original_root.clone())?;
    // The old same-volume workflow may reject a request after discovery.
    core.route_default_move(original.clone())?;
    let rejected_route = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(rejected_route)?;
    assert!(original.install.root.is_dir());

    core.route_default_move(original.clone())?;
    core.db
        .execute("DELETE FROM library WHERE id=?1", [original.id()])?;
    core.reload()?;
    let removed_game = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(removed_game)?;
    assert!(core.game(&original.id()).is_err());
    db::save(&core.db, &original)?;
    core.reload()?;

    let id = original.install.id;
    let destination = target.path().join("VN/Fixture");
    // A valid cross-volume decision opens review only. Superseding a cold
    // launch must not leave a target preselected for an unrelated visit.
    core.choose_root(target.path().to_owned())?;
    core.route_default_move(original.clone())?;
    let approved = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(approved)?;
    assert!(matches!(core.waiting, Some((STORAGE, ..))));
    assert!(core.pages.view(STORAGE).is_none() && !destination.exists());
    core.abandon_storage_entry(&View::LibraryTransfer(id));
    core.choose_root(original_root)?;
    let game_role = Role::App(ManagementKind::Game);
    core.open_management(
        ManagementKind::Game,
        Some(id),
        Some(View::Game(original.id(), crate::pages::GameTab::Install)),
    )?;
    present_actor(&mut core, game_role)?;
    let revision = core.pages.permits[&game_role].wire.revision;
    core.field(game_role, revision, "library-transfer", String::new())?;
    present_actor(&mut core, STORAGE)?;
    assert_eq!(
        core.pages.view(game_role),
        Some(View::Game(original.id(), crate::pages::GameTab::Install))
    );
    assert!(
        storage_page(&core)
            .field("transfer-review")
            .unwrap()
            .disabled
    );
    storage_press(&mut core, "transfer-choose")?;
    let Some(Pick::LocalDirectory(serial)) = core.file_requests.last_pick() else {
        anyhow::bail!("missing local directory picker");
    };
    let selection = || {
        Some(PickedPath {
            entry_hint: None,
            path: target.path().into(),
            directory: true,
        })
    };
    assert!(!core.transfer_selected(id, Pick::LocalDirectory(serial + 1), selection())?);
    assert!(core.transfer_selected(id, Pick::LocalDirectory(serial), selection())?);
    assert!(!core.transfer_selected(id, Pick::LocalDirectory(serial), selection())?);
    core.exchange_focus_to(Some(Role::Shell))?;
    core.render_page(STORAGE)?;
    assert!(storage_page(&core).field("transfer-review").is_some());
    storage_press(&mut core, "transfer-review")?;
    assert!(!core.transfers.busy() && core.frontend_available());
    assert!(core.transfers.blocks(id));
    core.begin_transfer(second.install.id)?;
    present_actor(&mut core, STORAGE)?;
    let revision = storage_page(&core).revision;
    core.field(STORAGE, revision, "transfer-name", "Edited".into())?;
    assert_eq!(
        storage_page(&core).field("transfer-name").unwrap().value,
        "Edited"
    );
    let message = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(message)?;
    assert_eq!(
        storage_page(&core).field("transfer-name").unwrap().value,
        "Edited"
    );
    core.begin_transfer(id)?;
    present_actor(&mut core, STORAGE)?;
    assert!(storage_page(&core).field("transfer-prepare").is_some());
    assert!(!target.path().join("VN").exists());

    core.control.idle.begin_explicit_sleep();
    storage_press(&mut core, "transfer-prepare")?;
    assert!(storage_page(&core)
        .field("transfer-prepare")
        .is_some_and(|f| !f.disabled));
    core.control.idle.finish_explicit_sleep(false);
    storage_press(&mut core, "transfer-prepare")?;
    assert!(core.transfers.busy() && !core.frontend_available());
    let message = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(message)?;
    assert!(target.path().join("VN").is_dir());
    assert!(!destination.exists());
    assert_eq!(storage_page(&core).style, Style::Confirm);
    assert_eq!(storage_page(&core).cursor, "back");
    assert_eq!(
        storage_page(&core)
            .field("destination")
            .context("missing confirmation path")?
            .detail,
        destination.to_string_lossy()
    );

    let stale = storage_page(&core).revision;
    core.cover_storage()?;
    core.field(STORAGE, stale, "transfer-confirm", String::new())?;
    assert!(!core.transfers.busy() && !destination.exists());
    storage_press(&mut core, "transfer-review")?;
    let reviewed = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(reviewed)?;
    assert_ne!(storage_page(&core).revision, stale);
    storage_press(&mut core, "transfer-confirm")?;
    core.cover_storage()?;
    assert!(core.transfers.blocks(id));
    assert!(core.transfers.busy());
    assert!(!core.archive_available(&original.id())?);
    // Execution remains owned by the service after A closes. B keeps its draft.
    core.back(STORAGE)?;
    core.exchange_focus_to(Some(Role::Shell))?;
    assert!(core.busy() && !core.frontend_available());
    core.execute(HOME, "exit")?;
    assert!(!core.done);
    while core.transfers.busy() {
        let message = core.transfers.reports.recv_timeout(WAIT)?;
        core.transfer_report(message)?;
    }
    let moved = core.game(&original.id())?;
    assert_eq!(moved.install.root, destination);
    assert!(moved.install.verify_origin());
    assert_eq!(moved.install.position_version, 1);
    assert!(!original.install.root.exists());
    assert!(!core.transfers.blocks(id));
    assert_eq!(
        storage_page(&core).field("transfer-name").unwrap().value,
        "Edited"
    );
    core.begin_transfer(id)?;
    present_actor(&mut core, STORAGE)?;
    assert!(core.archive_available(&original.id())?);
    assert!(storage_page(&core).field("transfer-current").is_some());
    storage_press(&mut core, "transfer-use-old")?;
    storage_press(&mut core, "transfer-use-old-confirm")?;
    assert!(storage_page(&core).field("transfer-stop").is_some());
    storage_press(&mut core, "transfer-stop")?;
    let cancelled = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(cancelled)?;
    assert_eq!(core.game(&original.id())?.install.root, destination);
    assert!(!core.transfers.busy());
    Ok(())
}
