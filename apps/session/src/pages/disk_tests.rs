//! Drive the real actor, page permits and isolated filesystem under Xvfb.
use super::*;
use std::os::unix::fs::PermissionsExt;
use wdeck_storage::{self as storage, ImportMode, ImportPlan, RootIdentity};
use wdeck_workflow::{Installation, ManagedRoot};

fn publish(core: &mut Core) -> Result<db::Record> {
    let source = core.paths.home.join("Downloads/Fixture");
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
    let job = storage::set_destination(
        &core.db,
        job.id,
        &storage::game_destination("VN", "Fixture")?,
    )?;
    storage::publish(&core.db, job.id, |tx, published| {
        db::register_workflow(
            tx,
            &Installation {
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

#[test]
#[ignore = "needs isolated Xvfb, network namespace and built Home"]
fn storage_actor_uninstall_and_reassociate() -> Result<()> {
    ensure!(enabled("WD_ISOLATED"), "isolated check only");
    let temp = tempfile::tempdir()?;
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
