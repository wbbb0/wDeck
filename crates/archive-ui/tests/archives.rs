use anyhow::Result;
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;
use wdeck_archive_ui::{after_exit, before_launch, policy, Archives, Outcome, Policy, SaveRoots};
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
    let notices = finish(&mut archives, &fixture)?;
    assert!(notices
        .iter()
        .any(|notice| matches!(notice, Outcome::Notify(_))));
    assert!(!archives.busy());
    Ok(())
}
