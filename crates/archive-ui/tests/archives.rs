use anyhow::Result;
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;
use wdeck_archive_ui::{
    after_exit, after_uncertain_exit, before_launch, policy, Archives, Outcome, Policy, SaveBase,
    SaveRoots, SaveSelection,
};
use wdeck_saves::{SaveStore, SnapshotKind};

struct Fixture {
    _temp: TempDir,
    store: PathBuf,
    roots: SaveRoots,
    install: Uuid,
    db: Connection,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path();
        let game = base.join("game");
        let prefix = base.join("pfx");
        fs::create_dir_all(game.join("save"))?;
        fs::create_dir_all(prefix.join("drive_c/users/steamuser/AppData/Roaming/作品"))?;
        fs::write(game.join("save/記録"), b"portable before")?;
        fs::write(
            prefix.join("drive_c/users/steamuser/AppData/Roaming/作品/config.dat"),
            b"prefix before",
        )?;
        let store = base.join("backups");
        let db = Connection::open(base.join("core.sqlite"))?;
        Ok(Self {
            _temp: temp,
            store,
            roots: SaveRoots {
                game,
                entry_dir: None,
                prefix: Some(prefix),
            },
            install: Uuid::new_v4(),
            db,
        })
    }

    fn open(&self) -> Result<Archives> {
        Archives::open(self.store.clone())
    }
}

fn finish(archives: &mut Archives, fixture: &Fixture) -> Result<Vec<Outcome>> {
    let event = archives.events().recv_timeout(Duration::from_secs(5))?;
    archives.handle(&fixture.db, event)
}

fn edit(
    archives: &mut Archives,
    fixture: &Fixture,
    field: &str,
    value: &str,
) -> Result<Vec<Outcome>> {
    let revision = archives.page().unwrap().revision;
    archives.edit(&fixture.db, revision, field, value.into())
}

#[test]
fn launch_guard_and_default_exit_capture_only_portable_save_data() -> Result<()> {
    let fixture = Fixture::new()?;
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    assert!(before_launch(&fixture.store, fixture.install, &fixture.roots).is_err());
    let snapshot = after_exit(
        &fixture.store,
        guard,
        &fixture.roots,
        policy(&fixture.db, fixture.install)?,
    )?
    .unwrap();
    assert_eq!(snapshot.kind, SnapshotKind::Automatic);
    assert_eq!(snapshot.files, 1);
    assert_eq!(snapshot.bytes, "portable before".len() as u64);
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    let disabled = Policy {
        automatic: false,
        ..Policy::default()
    };
    assert!(after_exit(&fixture.store, guard, &fixture.roots, disabled)?.is_none());
    let store = SaveStore::open(&fixture.store)?;
    assert_eq!(store.list(&store.lock(fixture.install)?)?.len(), 1);
    Ok(())
}

#[test]
fn uncertain_exit_retention_leaves_normal_and_independent_snapshots_intact() -> Result<()> {
    let fixture = Fixture::new()?;
    let configured = Policy {
        retain: 1,
        ..Policy::default()
    };
    let guard = || before_launch(&fixture.store, fixture.install, &fixture.roots);
    let store = SaveStore::open(&fixture.store)?;
    let lock = guard()?;
    let manual = store.snapshot(
        &lock,
        &fixture.roots,
        &[SaveSelection {
            base: SaveBase::Game,
            relative: "save".into(),
        }],
        SnapshotKind::Manual,
        1,
        &Default::default(),
    )?;
    store.restore(&lock, &fixture.roots, manual.id, &Default::default())?;
    drop(lock);
    let normal = after_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?.unwrap();
    let first = after_uncertain_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?
        .unwrap();
    let second =
        after_uncertain_exit(&fixture.store, guard()?, &fixture.roots, configured.clone())?
            .unwrap();
    assert_eq!(second.kind, SnapshotKind::UncertainExit);
    let disabled = Policy {
        automatic: false,
        ..configured.clone()
    };
    assert!(after_uncertain_exit(&fixture.store, guard()?, &fixture.roots, disabled)?.is_none());
    let lock = guard()?;
    let list = store.list(&lock)?;
    assert_eq!(list.len(), 4);
    assert!(list.iter().any(|snapshot| snapshot.id == manual.id));
    assert!(list
        .iter()
        .any(|snapshot| snapshot.kind == SnapshotKind::BeforeRestore));
    assert!(list.iter().any(|snapshot| snapshot.id == normal.id));
    assert!(list.iter().any(|snapshot| snapshot.id == second.id));
    assert!(!list.iter().any(|snapshot| snapshot.id == first.id));
    drop(lock);
    let newer = after_exit(&fixture.store, guard()?, &fixture.roots, configured)?.unwrap();
    let list = store.list(&guard()?)?;
    assert_eq!(list.len(), 4);
    assert!(!list.iter().any(|snapshot| snapshot.id == normal.id));
    assert!(list.iter().any(|snapshot| snapshot.id == newer.id));
    assert!(list.iter().any(|snapshot| snapshot.id == second.id));
    Ok(())
}

#[test]
fn unavailable_snapshot_is_reported_beside_the_usable_one() -> Result<()> {
    let fixture = Fixture::new()?;
    let capture = || {
        let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
        after_uncertain_exit(&fixture.store, guard, &fixture.roots, Policy::default())
    };
    let damaged = capture()?.unwrap();
    let good = capture()?.unwrap();
    fs::remove_file(
        fixture
            .store
            .join(fixture.install.to_string())
            .join("snapshots")
            .join(damaged.id.to_string())
            .join("manifest.json"),
    )?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let page = archives.page().unwrap();
    assert!(page.error.is_empty());
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == format!("unavailable-{}", damaged.id) && field.disabled));
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == format!("restore-{}", good.id)
            && field.label.contains("退出状态未确认")));
    assert!(!page
        .fields
        .iter()
        .any(|field| field.key == format!("restore-{}", damaged.id)));
    edit(&mut archives, &fixture, &format!("restore-{}", good.id), "")?;
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert!(archives.page().unwrap().error.is_empty());
    Ok(())
}

#[test]
fn policy_is_per_install_and_validates_manual_prefix_paths() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "portable", "false")?;
    edit(&mut archives, &fixture, "retain", "2")?;
    edit(&mut archives, &fixture, "manual-base", "1")?;
    edit(&mut archives, &fixture, "manual-path", "../outside")?;
    edit(&mut archives, &fixture, "manual-add", "")?;
    assert!(policy(&fixture.db, fixture.install)?.selected.is_empty());
    edit(
        &mut archives,
        &fixture,
        "manual-path",
        "drive_c/users/steamuser/AppData/Roaming/作品",
    )?;
    edit(&mut archives, &fixture, "manual-add", "")?;
    let configured = policy(&fixture.db, fixture.install)?;
    assert_eq!(configured.selected.len(), 1);
    assert!(!configured.discover_portable);
    assert_eq!(configured.retain, 2);
    assert_eq!(policy(&fixture.db, Uuid::new_v4())?, Policy::default());
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    let snapshot = after_exit(&fixture.store, guard, &fixture.roots, configured)?.unwrap();
    assert_eq!(snapshot.bytes, "prefix before".len() as u64);
    Ok(())
}

#[test]
fn restore_requires_selection_and_confirmation_and_keeps_current_backup() -> Result<()> {
    let fixture = Fixture::new()?;
    let guard = before_launch(&fixture.store, fixture.install, &fixture.roots)?;
    let snapshot = after_exit(&fixture.store, guard, &fixture.roots, Policy::default())?.unwrap();
    let path = fixture.roots.game.join("save/記録");
    fs::write(&path, b"portable after")?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    assert!(edit(&mut archives, &fixture, "restore-confirm", "")?.is_empty());
    edit(
        &mut archives,
        &fixture,
        &format!("restore-{}", snapshot.id),
        "",
    )?;
    assert_eq!(fs::read(&path)?, b"portable after");
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    let outcomes = finish(&mut archives, &fixture)?;
    assert!(outcomes
        .iter()
        .any(|outcome| matches!(outcome, Outcome::Notify(_))));
    assert_eq!(fs::read(&path)?, b"portable before");
    let store = SaveStore::open(&fixture.store)?;
    let snapshots = store.list(&store.lock(fixture.install)?)?;
    assert!(snapshots
        .iter()
        .any(|snapshot| snapshot.kind == SnapshotKind::BeforeRestore));
    Ok(())
}

#[test]
fn later_history_can_restore_an_older_snapshot_and_revokes_previous_page_actions() -> Result<()> {
    let fixture = Fixture::new()?;
    let store = SaveStore::open(&fixture.store)?;
    let lock = store.lock(fixture.install)?;
    let game_file = fixture.roots.game.join("save/記録");
    let selected = [SaveSelection {
        base: SaveBase::Game,
        relative: "save".into(),
    }];
    let mut by_id = std::collections::HashMap::new();
    for number in 0..42 {
        let data = format!("save version {number}").into_bytes();
        fs::write(&game_file, &data)?;
        let snapshot = store.snapshot(
            &lock,
            &fixture.roots,
            &selected,
            SnapshotKind::Manual,
            1,
            &Default::default(),
        )?;
        by_id.insert(snapshot.id, data);
    }
    let newest_state = fs::read(&game_file)?;
    let listing = store.list(&lock)?;
    let current_key = format!("restore-{}", listing[0].id);
    let older = listing
        .iter()
        .skip(40)
        .find(|entry| by_id[&entry.id] != newest_state)
        .unwrap()
        .id;
    let older_key = format!("restore-{older}");
    drop(lock);

    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    finish(&mut archives, &fixture)?;
    let first = archives.page().unwrap();
    assert_eq!(
        first
            .fields
            .iter()
            .filter(|f| f.key.starts_with("restore-"))
            .count(),
        40
    );
    assert!(first
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value == "第 1 页，共 2 页"));
    assert!(first.accepts(first.revision, &current_key, ""));
    assert!(!first.accepts(first.revision, &older_key, ""));
    edit(&mut archives, &fixture, "snapshots-next", "")?;
    let second = archives.page().unwrap();
    assert_eq!(
        second
            .fields
            .iter()
            .filter(|f| f.key.starts_with("restore-"))
            .count(),
        2
    );
    assert!(second
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value == "第 2 页，共 2 页"));
    assert!(second.accepts(second.revision, &older_key, ""));
    assert!(!second.accepts(second.revision, "snapshots-next", ""));
    assert!(archives
        .edit(&fixture.db, first.revision, &older_key, String::new())?
        .is_empty());
    assert!(archives
        .edit(&fixture.db, second.revision, &current_key, String::new())?
        .is_empty());

    edit(&mut archives, &fixture, "snapshots-previous", "")?;
    let back_to_first = archives.page().unwrap();
    assert!(back_to_first.accepts(back_to_first.revision, &current_key, ""));
    assert!(!back_to_first.accepts(back_to_first.revision, "snapshots-previous", ""));
    edit(&mut archives, &fixture, "snapshots-next", "")?;

    edit(&mut archives, &fixture, &older_key, "")?;
    let confirm = archives.page().unwrap();
    assert!(confirm.accepts(confirm.revision, "restore-confirm", ""));
    edit(&mut archives, &fixture, "restore-cancel", "")?;
    assert!(archives
        .page()
        .unwrap()
        .fields
        .iter()
        .any(|f| f.key == older_key));
    assert!(archives
        .edit(
            &fixture.db,
            confirm.revision,
            "restore-confirm",
            String::new()
        )?
        .is_empty());
    assert_eq!(fs::read(&game_file)?, newest_state);

    edit(&mut archives, &fixture, "refresh", "")?;
    finish(&mut archives, &fixture)?;
    let refreshed = archives.page().unwrap();
    assert!(refreshed
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value.starts_with("第 1 页")));
    assert!(!refreshed.accepts(refreshed.revision, &older_key, ""));
    edit(&mut archives, &fixture, "snapshots-next", "")?;
    edit(&mut archives, &fixture, &older_key, "")?;
    edit(&mut archives, &fixture, "restore-confirm", "")?;
    finish(&mut archives, &fixture)?;
    assert_eq!(fs::read(&game_file)?, by_id[&older]);
    assert!(archives
        .page()
        .unwrap()
        .fields
        .iter()
        .any(|f| f.key == "snapshots-page" && f.value.starts_with("第 1 页")));
    Ok(())
}

#[test]
fn stale_page_worker_never_replaces_another_install_page() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    let first = archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    let other = Uuid::new_v4();
    archives.view(&fixture.db, other, fixture.roots.clone())?;
    assert!(archives
        .edit(&fixture.db, first.revision, "automatic", "false".into())?
        .is_empty());
    finish(&mut archives, &fixture)?;
    finish(&mut archives, &fixture)?;
    assert_eq!(archives.page().unwrap().id, format!("saves:{other}"));
    assert!(policy(&fixture.db, other)?.automatic);
    Ok(())
}

#[test]
fn snapshot_remains_busy_after_closing_the_view_while_inspection_is_idle() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut archives = fixture.open()?;
    archives.view(&fixture.db, fixture.install, fixture.roots.clone())?;
    assert!(!archives.busy());
    finish(&mut archives, &fixture)?;
    edit(&mut archives, &fixture, "snapshot", "")?;
    assert!(archives.busy());
    assert!(matches!(archives.back().as_slice(), [Outcome::Close]));
    assert!(archives.busy());
    assert!(archives.busy_for(fixture.install));
    assert!(archives.removal_guard(fixture.install).is_err());
    assert!(!archives.busy_for(Uuid::new_v4()));
    let notices = finish(&mut archives, &fixture)?;
    assert!(notices
        .iter()
        .any(|notice| matches!(notice, Outcome::Notify(_))));
    assert!(!archives.busy());
    assert!(archives.removal_guard(fixture.install).is_ok());
    Ok(())
}

#[test]
fn removal_checks_exclusive_original_id_and_interrupted_restore() -> Result<()> {
    let fixture = Fixture::new()?;
    let archives = fixture.open()?;
    let store = SaveStore::open(&fixture.store)?;
    let guard = archives.removal_guard(fixture.install)?;
    assert!(store.lock(fixture.install).is_err());
    drop(guard);
    let active = fixture
        .store
        .join(fixture.install.to_string())
        .join("restore-active");
    fs::create_dir(&active)?;
    assert!(archives.removal_guard(fixture.install).is_err());
    assert!(active.is_dir());
    Ok(())
}

#[test]
fn verified_browsing_and_post_exit_backup_reject_a_replacement_directory() -> Result<()> {
    let fixture = Fixture::new()?;
    let origin = wdeck_archive_ui::RootIdentity::capture(&fixture.roots.game)?;
    let guard = wdeck_archive_ui::before_launch_with_origin(
        &fixture.store,
        fixture.install,
        &fixture.roots,
        Some(&origin),
    )?;
    fs::rename(&fixture.roots.game, fixture._temp.path().join("offline"))?;
    fs::create_dir_all(fixture.roots.game.join("save"))?;
    fs::write(
        fixture.roots.game.join("save/unrelated"),
        b"must remain untouched",
    )?;
    assert!(after_exit(&fixture.store, guard, &fixture.roots, Policy::default()).is_err());
    let mut archives = fixture.open()?;
    archives.view_with_origin(
        &fixture.db,
        fixture.install,
        fixture.roots.clone(),
        Some(origin),
    )?;
    finish(&mut archives, &fixture)?;
    let page = archives.page().unwrap();
    assert!(page
        .fields
        .iter()
        .all(|field| !field.key.starts_with("candidate-")));
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == "snapshot" && field.disabled));
    assert_eq!(
        fs::read(fixture.roots.game.join("save/unrelated"))?,
        b"must remain untouched"
    );
    Ok(())
}
