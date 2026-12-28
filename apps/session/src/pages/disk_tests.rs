//! Drive the real actor, page permits and isolated filesystem under Xvfb.
use super::*;
use std::os::unix::fs::PermissionsExt;
use wdeck_storage::{self as storage, ImportMode, ImportPlan, RootIdentity};
use wdeck_workflow::{Installation, ManagedRoot};

pub(super) fn publish(core: &mut Core) -> Result<db::Record> {
    publish_named(core, "Fixture")
}

fn publish_named(core: &mut Core, name: &str) -> Result<db::Record> {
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
            library_root: Some(library.clone()),
            destination: None,
            mode: ImportMode::Copy,
        },
    )?;
    let prepared = storage::prepare(&job, &Default::default(), &Default::default())?;
    storage::record_prepared(&core.db, job.id, &prepared)?;
    let job = storage::set_destination(&core.db, job.id, &storage::game_destination("VN", name)?)?;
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
                managed: Some(ManagedRoot {
                    root: library.clone(),
                    origin: RootIdentity::capture(&library)?,
                }),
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

fn page(core: &Core) -> &Page {
    &core.pages.permits[&HOME].wire
}

fn press(core: &mut Core, key: &str) -> Result<()> {
    let p = page(core);
    assert!(
        p.accepts(p.revision, key, ""),
        "missing {key} on {}: {}",
        p.id,
        p.error
    );
    core.field(HOME, p.revision, key, String::new())
}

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
    let home = temp.path().to_owned();
    let data = home.join("data");
    let paths = Paths {
        prefixes: data.join("prefixes"),
        saves: data.join("saves"),
        art: data.join("art"),
        bin: std::env::var("WD_STORAGE_BIN")?.into(),
        runtime: home.join("runtime"),
        platform: home.join("platform"),
        home,
        data,
    };
    for path in [&paths.prefixes, &paths.saves, &paths.art, &paths.runtime] {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(paths)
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
    let a = View::Saves(first.id());
    let b = View::Saves(second.id());
    core.push(HOME, a.clone())?;
    finish_archive(&mut core)?;
    let revision = page(&core).revision;
    core.field(HOME, revision, "manual-path", "save".into())?;
    press(&mut core, "manual-add")?;
    press(&mut core, "exchange-open")?;
    press(&mut core, "exchange-export")?;
    let ticket = core
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("missing archive ticket")?;
    let first_owner = core.pages.archive.unwrap();
    core.push(HOME, b.clone())?;
    finish_archive(&mut core)?;
    let before = page(&core).revision;
    let epoch = core.focus.epoch;
    core.archive_selection(ticket, None)?;
    assert_eq!(core.focus.epoch, epoch);
    assert_eq!(page(&core).revision, before);
    assert_eq!(core.pages.view(HOME), Some(b.clone()));
    assert!(core.archives.picker_owner(ticket).is_none());
    core.push(HOME, a.clone())?;
    assert_eq!(core.pages.archive, Some(first_owner));
    assert!(page(&core).field("exchange-export").is_some());
    core.back(HOME)?;
    let close = core.archives.back();
    core.push(HOME, a.clone())?;
    assert_ne!(core.pages.archive, Some(first_owner));
    core.save_result(close)?;
    core.archive_selection(ticket, None)?;
    assert_eq!(core.pages.view(HOME), Some(a.clone()));
    finish_archive(&mut core)?;
    press(&mut core, "clear-saves")?;
    finish_archive(&mut core)?;
    assert!(core.archives.busy_for_repair(first.install.id));
    core.push(HOME, b.clone())?;
    assert!(!core.archives.busy_for_repair(second.install.id));
    assert!(core.archives.busy_for_repair(first.install.id));
    core.back(HOME)?;
    assert_eq!(core.pages.view(HOME), Some(a));
    assert!(page(&core).field("change-confirm").is_some());
    core.forget_page_client(HOME)?;
    assert!(!core.archives.busy_for_repair(first.install.id));
    assert!(first.install.root.join("save/slot").is_file());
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
        assert!(page.accepts(page.revision, key, ""), "missing {key} on {}", page.id);
        core.field(GAME, page.revision, key, String::new())
    }
    // Only the final compositor acknowledgement is simulated. Exercise the
    // actual instance registry, per-window stack and page permissions.
    fn focus_game(core: &mut Core, window: u32) -> Result<String> {
        let (role, task, _, _) = core.waiting.take().context("missing Game destination")?;
        assert_eq!(role, GAME);
        core.focus.current = Some(crate::focus::Scene {
            base: crate::focus::Target::ui(GAME, window, task.clone()),
            layer: None,
        });
        core.focus.phase = crate::focus::Phase::Idle;
        core.focus.confirmed = true;
        core.present_management(GAME, &task)?;
        Ok(task)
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
    let first_task = focus_game(&mut core, 1)?;
    press(&mut core, "repair-entry")?;
    let a = core.pages.view(GAME);
    let old_revision = page(&core).revision;
    press(&mut core, "choose")?;
    let ticket = core
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("missing repair ticket")?;
    let (draft, install) = core.repair_picker_owner(ticket).context("missing draft")?;
    assert_eq!(Some(View::Repair(draft)), a);
    assert_eq!(install, first.install.id);
    core.game_action(&second.id(), GameAction::Details)?;
    let second_task = focus_game(&mut core, 2)?;
    assert_ne!(first_task, second_task);
    assert!(core.start_repair(GAME, first.clone(), repair::Kind::Entry).is_err());
    press(&mut core, "repair-entry")?;
    let b = core.pages.view(GAME);
    assert_ne!(a, b);
    core.field(GAME, old_revision, "choose", String::new())?;
    assert_eq!(core.pages.view(GAME), b);
    core.repair_selection(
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
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("missing other repair ticket")?;
    core.repair_selection(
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
    assert_eq!(focus_game(&mut core, 1)?, first_task);
    assert_eq!(core.pages.view(GAME), a);
    assert_eq!(core.pages.stacks[&GAME].len(), 2);
    press(&mut core, "apply")?;
    core.go(&second_task)?;
    assert_eq!(focus_game(&mut core, 2)?, second_task);
    assert_eq!(core.pages.view(GAME), b);
    core.go(&first_task)?;
    assert_eq!(focus_game(&mut core, 1)?, first_task);
    assert_eq!(core.pages.view(GAME), a);
    assert!(core.repairing(first.install.id));
    let result = core.repair.receive.recv_timeout(WAIT)?;
    core.repair_complete(result)?;
    assert!(!core.repairing(first.install.id));
    assert_eq!(db::get(&core.db, &first.id())?, Some(first));
    assert!(page(&core).field("apply").is_none());
    press(&mut core, "choose")?;
    let ticket = core
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("missing second ticket")?;
    core.cancel_storage_pickers()?;
    core.repair_selection(ticket, None)?;
    assert!(core.pending_files.is_none());
    assert_eq!(core.pages.view(GAME), a);
    core.forget_page_client(GAME)?;
    assert!(core.pages.view(GAME).is_none());
    core.pages.root_picker = true;
    core.pending_files = Some((Some(Pick::Root), temp.path().to_owned()));
    core.enter_management_page(LAYOUTS, View::Layout(None))?;
    core.forget_page_client(HOME)?;
    assert!(!core.pages.root_picker && core.pending_files.is_none());
    assert_eq!(core.pages.view(LAYOUTS), Some(View::Layout(None)));
    core.push(HOME, View::Power)?;
    core.forget_page_client(LAYOUTS)?;
    assert_eq!(core.pages.view(HOME), Some(View::Power));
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
    let revision = page(&core).revision;
    core.field(HOME, revision, "transfer-name", "Edited".into())?;
    press(&mut core, "transfer-choose")?;
    let old = core
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("missing first picker")?;
    assert!(core.transfers.match_picker(old));

    // Closing the task removes input authority immediately, even when the
    // compositor must keep its last frame until the next activation.
    core.retire_files()?;
    assert!(core.remove_after.contains(&Role::Files));
    assert!(!core.transfers.match_picker(old));
    assert!(!core.transfer_selected(old, None)?);
    assert_eq!(page(&core).field("transfer-name").unwrap().value, "Edited");

    // An old window finishing its transition must not sweep a new request.
    press(&mut core, "transfer-choose")?;
    let next = core
        .pending_files
        .as_ref()
        .and_then(|(pick, _)| *pick)
        .context("missing second picker")?;
    assert_ne!(old, next);
    core.retire_client(Role::Files);
    assert!(!core.remove_after.contains(&Role::Files));
    assert!(core.transfers.match_picker(next));
    assert!(!core.transfer_selected(old, None)?);
    core.cancel_storage_pickers()?;
    assert!(!core.transfers.match_picker(next));
    assert_eq!(page(&core).field("transfer-name").unwrap().value, "Edited");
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
    scan(&mut core)?;
    assert_eq!(page(&core).fields[0].key, "volume");
    assert!(page(&core).field("free").is_none());
    press(&mut core, "scope")?;
    assert!(page(&core).field("free").is_some());
    press(&mut core, "games")?;
    press(&mut core, &format!("game:{id}"))?;
    press(&mut core, "games")?;
    press(&mut core, "uninstall")?;
    assert_eq!(page(&core).cursor, "back");
    assert!(page(&core).field("root-0").is_some());
    let stale = page(&core).revision;
    press(&mut core, "back")?;
    press(&mut core, "uninstall")?;
    core.field(HOME, stale, "yes", String::new())?;
    assert!(!core.disk.busy());
    core.pending_launch.insert(game.id(), Instant::now());
    press(&mut core, "yes")?;
    assert!(!core.disk.busy() && root.is_dir());
    core.pending_launch.clear();
    core.render_page(HOME)?;
    press(&mut core, "uninstall")?;
    press(&mut core, "yes")?;
    assert!(core.disk.blocks(id));
    finish(&mut core)?;
    assert!(!root.exists(), "{}", page(&core).error);
    assert!(db::get(&core.db, &game.id())?.is_none());
    let store = wdeck_saves::SaveStore::open(&core.paths.saves)?;
    let snapshots = store.list(&store.lock(id)?)?;
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        snapshots[0].kind,
        wdeck_saves::SnapshotKind::BeforeUninstall
    );
    while page(&core).id != "disk" {
        press(&mut core, "back")?;
    }
    let new = publish(&mut core)?;
    assert_ne!(id, new.install.id);
    scan(&mut core)?;
    press(&mut core, "detached")?;
    press(&mut core, &format!("game:{id}"))?;
    press(&mut core, "associate")?;
    let choose = format!("attach:{}", new.install.id);
    press(&mut core, &choose)?;
    assert!(page(&core).field("entry-0").is_some());
    let prefix = core.paths.prefixes.join(new.id());
    fs::create_dir(&prefix)?;
    press(&mut core, "yes")?;
    finish(&mut core)?;
    assert!(core.game(&new.id()).is_ok());
    fs::remove_dir(prefix)?;
    press(&mut core, &choose)?;
    press(&mut core, "yes")?;
    finish(&mut core)?;
    assert!(core.game(&new.id()).is_err(), "{}", page(&core).error);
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
    // A -> B -> A can have the same focus epoch and page identity. A late
    // volume check must not navigate on behalf of the earlier visit.
    core.push(HOME, View::Details(original.id()))?;
    core.route_default_move(original.clone())?;
    core.push(HOME, View::Details(second.id()))?;
    core.back(HOME)?;
    let old = core.transfers.reports.recv_timeout(WAIT)?;
    let library_transfer::Report::DefaultRoute(request, install, target, _) = old else {
        anyhow::bail!("missing default route check");
    };
    core.transfer_report(library_transfer::Report::DefaultRoute(
        request,
        install,
        target,
        Ok(true),
    ))?;
    assert_eq!(core.pages.view(HOME), Some(View::Details(original.id())));
    core.back(HOME)?;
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
    let target = tempfile::tempdir_in(
        std::env::var_os("WDECK_FILE_ACTIONS_TEST_VOLUME")
            .context("missing isolated test volume")?,
    )?;
    let destination = target.path().join("VN/Fixture");
    core.push(HOME, View::Details(original.id()))?;
    press(&mut core, "library-transfer")?;
    press(&mut core, "transfer-choose")?;
    let Some((Some(Pick::LocalDirectory(serial)), _)) = &core.pending_files else {
        anyhow::bail!("missing local directory picker");
    };
    let serial = *serial;
    let selection = || {
        Some(PickedPath {
            entry_hint: None,
            path: target.path().into(),
            directory: true,
        })
    };
    assert!(!core.transfer_selected(Pick::LocalDirectory(serial + 1), selection())?);
    assert!(core.transfer_selected(Pick::LocalDirectory(serial), selection())?);
    assert!(!core.transfer_selected(Pick::LocalDirectory(serial), selection())?);
    core.exchange_focus_to(Some(Role::Shell))?;
    core.render_page(HOME)?;
    assert!(page(&core).field("transfer-review").is_some());
    press(&mut core, "transfer-review")?;
    assert!(!core.transfers.busy() && core.frontend_available());
    assert!(core.transfers.blocks(id));
    core.begin_transfer(second.install.id)?;
    let revision = page(&core).revision;
    core.field(HOME, revision, "transfer-name", "Edited".into())?;
    assert_eq!(page(&core).field("transfer-name").unwrap().value, "Edited");
    let message = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(message)?;
    assert_eq!(page(&core).field("transfer-name").unwrap().value, "Edited");
    core.begin_transfer(id)?;
    assert!(page(&core).field("transfer-prepare").is_some());
    assert!(!target.path().join("VN").exists());

    core.control.idle.begin_explicit_sleep();
    press(&mut core, "transfer-prepare")?;
    assert!(page(&core)
        .field("transfer-prepare")
        .is_some_and(|f| !f.disabled));
    core.control.idle.finish_explicit_sleep(false);
    press(&mut core, "transfer-prepare")?;
    assert!(core.transfers.busy() && !core.frontend_available());
    let message = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(message)?;
    assert!(target.path().join("VN").is_dir());
    assert!(!destination.exists());
    assert_eq!(page(&core).style, Style::Confirm);
    assert_eq!(page(&core).cursor, "back");
    assert_eq!(
        page(&core)
            .field("destination")
            .context("missing confirmation path")?
            .detail,
        destination.to_string_lossy()
    );

    press(&mut core, "transfer-confirm")?;
    assert!(core.transfers.blocks(id));
    assert!(core.transfers.busy());
    assert!(!core.archive_available(&original.id())?);
    // Execution remains owned by the service after A closes. B keeps its draft.
    core.back(HOME)?;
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
    assert_eq!(page(&core).field("transfer-name").unwrap().value, "Edited");
    core.begin_transfer(id)?;
    assert!(core.archive_available(&original.id())?);
    assert!(page(&core).field("transfer-current").is_some());
    press(&mut core, "transfer-use-old")?;
    press(&mut core, "transfer-use-old-confirm")?;
    assert!(page(&core).field("transfer-stop").is_some());
    press(&mut core, "transfer-stop")?;
    let cancelled = core.transfers.reports.recv_timeout(WAIT)?;
    core.transfer_report(cancelled)?;
    assert_eq!(core.game(&original.id())?.install.root, destination);
    assert!(!core.transfers.busy());
    Ok(())
}
