use anyhow::Result;
use rusqlite::{params, Connection, Transaction};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;
use wdeck_protocol::{Artwork, Pick, PickedPath, Runner};
use wdeck_workflow::{Installation, Outcome, Workflow, DRAFT_TASK};

fn file(path: PathBuf) -> PickedPath {
    PickedPath {
        path,
        directory: false,
    }
}
fn folder(path: PathBuf) -> PickedPath {
    PickedPath {
        path,
        directory: true,
    }
}

struct Fixture {
    _temp: TempDir,
    source: PathBuf,
    library: PathBuf,
    art: PathBuf,
    db: Connection,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("作品");
        let library = temp.path().join("library");
        let art = temp.path().join("art");
        fs::create_dir(&source)?;
        fs::create_dir(&library)?;
        fs::create_dir(&art)?;
        fs::write(source.join("起動.exe"), b"synthetic fixture")?;
        let db = Connection::open(temp.path().join("core.sqlite"))?;
        db.execute_batch("CREATE TABLE installations(id TEXT PRIMARY KEY, data TEXT)")?;
        Ok(Self {
            _temp: temp,
            source,
            library,
            art,
            db,
        })
    }

    fn open(&self) -> Result<Workflow> {
        Workflow::open(&self.db, self.library.clone(), self.art.clone())
    }

    fn count(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT COUNT(*) FROM installations", [], |row| row.get(0))?)
    }

    fn installation(&self) -> Result<Installation> {
        Ok(Installation {
            id: Uuid::new_v4(),
            name: "已登记的游戏".into(),
            developer: String::new(),
            origin: Some(wdeck_storage::RootIdentity::capture(&self.source)?),
            root: self.source.clone(),
            entry: self.source.join("起動.exe"),
            runner: Runner::Proton,
            art: Artwork::default(),
            vndb_work: None,
            vndb_release: None,
        })
    }
}

fn start_edit(wizard: &mut Workflow, fixture: &Fixture, existing: Installation) -> Result<String> {
    let out = wizard.edit(&fixture.db, existing)?;
    assert!(matches!(out.as_slice(), [Outcome::Show(key)] if key == DRAFT_TASK));
    let out = field(wizard, fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected editor task");
    };
    Ok(key.clone())
}

fn register(db: &Transaction<'_>, installation: &Installation) -> Result<()> {
    db.execute(
        "INSERT INTO installations VALUES (?1, ?2)
        ON CONFLICT(id) DO UPDATE SET data=excluded.data",
        params![
            installation.id.to_string(),
            serde_json::to_string(installation)?
        ],
    )?;
    Ok(())
}

fn field(
    wizard: &mut Workflow,
    fixture: &Fixture,
    key: &str,
    field: &str,
    value: &str,
) -> Result<Vec<Outcome>> {
    let revision = wizard.page(key).unwrap().revision;
    wizard.field(&fixture.db, key, revision, field, value.into(), register)
}

fn event<F>(wizard: &mut Workflow, fixture: &Fixture, register: F) -> Result<Vec<Outcome>>
where
    F: FnOnce(&Transaction<'_>, &Installation) -> Result<()>,
{
    let event = wizard.events().recv_timeout(Duration::from_secs(5))?;
    wizard.handle(&fixture.db, event, register)
}

fn start_copy(wizard: &mut Workflow, fixture: &Fixture) -> Result<String> {
    wizard.add_from(&fixture.db, folder(fixture.source.clone()))?;
    field(wizard, fixture, DRAFT_TASK, "mode", "1")?;
    let outcomes = field(wizard, fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = outcomes.as_slice() else {
        panic!("expected task switch");
    };
    Ok(key.clone())
}

fn reach_confirm(wizard: &mut Workflow, fixture: &Fixture, key: &str) -> Result<()> {
    for _ in 0..10 {
        if wizard
            .page(key)
            .unwrap()
            .fields
            .iter()
            .any(|field| field.key == "metadata-next")
        {
            break;
        }
        event(wizard, fixture, register)?;
    }
    field(wizard, fixture, key, "metadata-next", "")?;
    field(wizard, fixture, key, "art-next", "")?;
    assert_eq!(wizard.page(key).unwrap().primary, "confirm");
    Ok(())
}

fn draft_mode(wizard: &Workflow) -> usize {
    let field = wizard
        .page(DRAFT_TASK)
        .unwrap()
        .fields
        .into_iter()
        .find(|field| field.key == "mode")
        .unwrap();
    let wdeck_protocol::Control::Choice { index, .. } = field.control else {
        panic!("expected file handling choice");
    };
    index
}

#[test]
fn shared_path_names_do_not_override_mode_and_explicit_copy_survives_reselection() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let nas = fixture._temp.path().join("NasRoot/Game");
    let gvfs = PathBuf::from("/run/user/1000/gvfs/smb-share:server=fixture/FakeGame");
    for source in [&nas, &gvfs] {
        wizard.add_from(&fixture.db, folder(source.clone()))?;
        assert_eq!(draft_mode(&wizard), 0);
        wizard.cancel(&fixture.db, DRAFT_TASK)?;
    }

    wizard.add_from(&fixture.db, folder(nas.clone()))?;
    field(&mut wizard, &fixture, DRAFT_TASK, "mode", "1")?;
    field(&mut wizard, &fixture, DRAFT_TASK, "pick-source", "")?;
    wizard.select(&fixture.db, DRAFT_TASK, Pick::Source, folder(gvfs))?;
    assert_eq!(draft_mode(&wizard), 1);
    field(&mut wizard, &fixture, DRAFT_TASK, "pick-source", "")?;
    wizard.select(
        &fixture.db,
        DRAFT_TASK,
        Pick::Source,
        file(nas.join("archive.part2.RAR")),
    )?;
    assert_eq!(draft_mode(&wizard), 2);
    field(&mut wizard, &fixture, DRAFT_TASK, "mode", "1")?;
    field(&mut wizard, &fixture, DRAFT_TASK, "pick-source", "")?;
    wizard.select(
        &fixture.db,
        DRAFT_TASK,
        Pick::Source,
        file(nas.join("other.RAR")),
    )?;
    assert_eq!(draft_mode(&wizard), 1);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn directory_hint_prevents_archive_detection_and_files_cannot_move() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let dir = fixture.source.with_file_name("Game.rar");
    fs::create_dir(&dir)?;
    wizard.add_from(&fixture.db, folder(dir))?;
    assert_eq!(draft_mode(&wizard), 0);
    let draft = wizard.page(DRAFT_TASK).unwrap();
    assert!(draft.accepts(draft.revision, "mode", "3"));
    field(&mut wizard, &fixture, DRAFT_TASK, "pick-source", "")?;
    wizard.select(
        &fixture.db,
        DRAFT_TASK,
        Pick::Source,
        file(fixture.source.join("起動.exe")),
    )?;
    let draft = wizard.page(DRAFT_TASK).unwrap();
    assert!(!draft.accepts(draft.revision, "mode", "3"));
    assert_eq!(draft_mode(&wizard), 0);
    Ok(())
}

#[test]
fn local_reference_scans_and_registers_original_tree_without_staging() -> Result<()> {
    let fixture = Fixture::new()?;
    let source = fixture._temp.path().join("NasRoot/LocalGame");
    let entry = source.join("起動.exe");
    fs::create_dir_all(&source)?;
    fs::write(&entry, b"local executable fixture")?;
    let (dev, inode) = (fs::metadata(&entry)?.dev(), fs::metadata(&entry)?.ino());
    let mut wizard = fixture.open()?;
    wizard.add_from(&fixture.db, folder(source.clone()))?;
    let out = field(&mut wizard, &fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected reference task");
    };
    let jobs = wdeck_storage::list(&fixture.db)?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].plan.mode, wdeck_storage::ImportMode::Reference);
    assert!(jobs[0].plan.library_root.is_none());
    reach_confirm(&mut wizard, &fixture, key)?;
    assert_eq!(fs::read_dir(&fixture.library)?.count(), 0);
    field(&mut wizard, &fixture, key, "confirm", "")?;
    let published = loop {
        let outcomes = event(&mut wizard, &fixture, register)?;
        if let Some(Outcome::Published(published)) = outcomes
            .into_iter()
            .find(|output| matches!(output, Outcome::Published(_)))
        {
            break published;
        }
    };
    assert_eq!(published.root, source);
    assert_eq!(published.entry, entry);
    assert_eq!(fs::read(&entry)?, b"local executable fixture");
    let actual = fs::metadata(&entry)?;
    assert_eq!((actual.dev(), actual.ino()), (dev, inode));
    assert_eq!(fs::read_dir(&fixture.library)?.count(), 0);
    assert!(!source.join(".wdeck-staging").exists());
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

#[test]
fn unsupported_reference_can_be_cancelled_before_choosing_copy() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    // procfs is a real unsupported mount with no dependency on a NAS fixture.
    let source = PathBuf::from("/proc/version");
    wizard.add_from(&fixture.db, file(source.clone()))?;
    let out = field(&mut wizard, &fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected reference task");
    };
    event(&mut wizard, &fixture, register)?;
    let page = wizard.page(key).unwrap();
    assert!(page.error.contains("复制到库"));
    assert!(page
        .fields
        .iter()
        .any(|field| field.key == "close" && field.label == "取消原地登记"));
    field(&mut wizard, &fixture, key, "close", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.page(key).is_none());
    assert_eq!(fixture.count()?, 0);
    wizard.add_from(&fixture.db, file(source))?;
    field(&mut wizard, &fixture, DRAFT_TASK, "mode", "1")?;
    assert_eq!(draft_mode(&wizard), 1);
    Ok(())
}

#[test]
fn one_draft_multiple_jobs_and_copy_publish() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    wizard.add_from(&fixture.db, folder(fixture.source.clone()))?;
    wizard.add_from(&fixture.db, folder(fixture.library.clone()))?;
    assert_eq!(wizard.cards().len(), 1);
    let page = wizard.page(DRAFT_TASK).unwrap();
    let source = page
        .fields
        .iter()
        .find(|field| field.key == "pick-source")
        .unwrap();
    assert_eq!(source.value, "作品");
    assert!(wizard
        .field(
            &fixture.db,
            DRAFT_TASK,
            page.revision + 1,
            "mode",
            "2".into(),
            register
        )?
        .is_empty());
    let key = start_copy(&mut wizard, &fixture)?;
    wizard.add(&fixture.db)?;
    assert_eq!(wizard.cards().len(), 2);
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    let installation = loop {
        let outcomes = event(&mut wizard, &fixture, register)?;
        if let Some(Outcome::Published(result)) = outcomes
            .into_iter()
            .find(|outcome| matches!(outcome, Outcome::Published(_)))
        {
            break result;
        }
    };
    assert_eq!(installation.root, fixture.library.join("作品"));
    assert_eq!(installation.entry, installation.root.join("起動.exe"));
    assert!(fixture.source.join("起動.exe").is_file());
    assert_eq!(fixture.count()?, 1);
    assert!(wizard.page(DRAFT_TASK).is_some());
    Ok(())
}

#[test]
fn offline_existing_steam_metadata_update_keeps_entry_and_never_prepares_files() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = Installation {
        origin: None,
        id: Uuid::new_v4(),
        name: "Old title".into(),
        developer: "Maker".into(),
        root: PathBuf::from("/unavailable/steam-library"),
        entry: PathBuf::from("/unavailable/steam-library/game.exe"),
        runner: Runner::Steam,
        art: Artwork::default(),
        vndb_work: None,
        vndb_release: None,
    };
    wizard.edit(&fixture.db, existing.clone())?;
    let outcomes = field(&mut wizard, &fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = outcomes.as_slice() else {
        panic!("expected edit task");
    };
    assert!(!wizard
        .page(key)
        .unwrap()
        .fields
        .iter()
        .any(|f| f.key == "inspect-pe"));
    field(&mut wizard, &fixture, key, "name", "New title")?;
    field(&mut wizard, &fixture, key, "metadata-next", "")?;
    let artwork = wizard.page(key).unwrap();
    assert!(artwork.fields.iter().any(|f| f.key == "local-icon"));
    assert!(!artwork.fields.iter().any(|f| f.key == "inspect-pe"));
    field(&mut wizard, &fixture, key, "art-next", "")?;
    let outcomes = field(&mut wizard, &fixture, key, "confirm", "")?;
    let [Outcome::Published(result)] = outcomes.as_slice() else {
        panic!("expected metadata commit");
    };
    assert_eq!(result.name, "New title");
    assert_eq!(result.entry, existing.entry);
    assert_eq!(result.runner, Runner::Steam);
    assert_eq!(result.id, existing.id);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn editing_another_game_cannot_open_the_current_unrelated_draft() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = fixture.installation()?;
    wizard.add_from(&fixture.db, folder(fixture.source.clone()))?;
    let revision = wizard.page(DRAFT_TASK).unwrap().revision;
    let blocked = wizard.edit(&fixture.db, existing.clone())?;
    assert!(matches!(blocked.as_slice(), [Outcome::Notify(_)]));
    assert!(!wizard.editing(&existing.id));
    assert_eq!(wizard.page(DRAFT_TASK).unwrap().revision, revision);
    wizard.cancel(&fixture.db, DRAFT_TASK)?;

    wizard.edit(&fixture.db, existing.clone())?;
    assert!(
        matches!(wizard.edit(&fixture.db, existing.clone())?.as_slice(), [Outcome::Show(key)] if key == DRAFT_TASK)
    );
    let another = Installation {
        id: Uuid::new_v4(),
        name: "另一个游戏".into(),
        ..existing.clone()
    };
    assert!(matches!(
        wizard.edit(&fixture.db, another.clone())?.as_slice(),
        [Outcome::Notify(_)]
    ));
    assert!(matches!(
        wizard
            .add_from(&fixture.db, folder(fixture.source.clone()))?
            .as_slice(),
        [Outcome::Notify(_)]
    ));
    assert!(wizard.editing(&existing.id));
    assert!(!wizard.editing(&another.id));
    let editing = wizard.page(DRAFT_TASK).unwrap();
    assert!(editing.title.contains(&existing.name));
    assert!(editing
        .fields
        .iter()
        .any(|field| field.key == "editing-game" && field.value == existing.name));
    Ok(())
}

#[test]
fn failed_or_cancelled_installed_pe_read_keeps_editor_safe_and_local_art_available() -> Result<()> {
    let fixture = Fixture::new()?;
    let existing = fixture.installation()?;
    let mut wizard = fixture.open()?;
    let key = start_edit(&mut wizard, &fixture, existing.clone())?;
    field(&mut wizard, &fixture, &key, "metadata-next", "")?;
    let revision = wizard.page(&key).unwrap().revision;
    drop(wizard);

    let previous = fixture._temp.path().join("previous-root");
    fs::rename(&existing.root, &previous)?;
    fs::create_dir(&existing.root)?;
    fs::write(&existing.entry, b"replacement entry")?;
    let mut reopened = fixture.open()?;
    assert!(!reopened.busy());
    assert!(reopened.events().is_empty());
    assert!(reopened
        .field(
            &fixture.db,
            &key,
            revision,
            "inspect-pe",
            String::new(),
            register
        )?
        .is_empty());
    assert!(!reopened.busy());
    field(&mut reopened, &fixture, &key, "inspect-pe", "")?;
    assert!(reopened.busy());
    event(&mut reopened, &fixture, register)?;
    let artwork = reopened.page(&key).unwrap();
    assert!(artwork.error.contains("无法读取"));
    assert!(artwork.fields.iter().any(|field| field.key == "local-icon"));
    assert!(!artwork
        .fields
        .iter()
        .any(|field| field.key.starts_with("pe-icon-")));

    field(&mut reopened, &fixture, &key, "inspect-pe", "")?;
    reopened.cancel(&fixture.db, &key)?;
    let replacement_editor = start_edit(&mut reopened, &fixture, existing.clone())?;
    assert_ne!(replacement_editor, key);
    assert!(reopened.busy());
    event(&mut reopened, &fixture, register)?;
    assert!(!reopened.busy());
    assert!(reopened.page(&key).is_none());
    assert!(reopened.page(&replacement_editor).unwrap().error.is_empty());
    assert_eq!(fixture.count()?, 0);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn cancelling_before_worker_completion_does_not_publish() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    assert!(wizard.busy());
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.busy());
    for _ in 0..10 {
        if wizard.page(&key).is_none() {
            break;
        }
        event(&mut wizard, &fixture, register)?;
    }
    assert!(wizard.page(&key).is_none());
    assert!(!wizard.busy());
    assert!(fixture.source.join("起動.exe").exists());
    assert_eq!(fixture.count()?, 0);
    assert_eq!(
        fs::read_dir(fixture.library.join(".wdeck-staging")).map_or(0, |dir| dir.count()),
        0
    );
    Ok(())
}

#[test]
fn open_edit_is_unique_and_idle_editor_does_not_prevent_quit() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = Installation {
        origin: None,
        id: Uuid::new_v4(),
        name: "existing".into(),
        developer: String::new(),
        root: fixture.source.clone(),
        entry: fixture.source.join("起動.exe"),
        runner: Runner::Proton,
        art: Artwork::default(),
        vndb_work: None,
        vndb_release: None,
    };
    wizard.edit(&fixture.db, existing.clone())?;
    assert!(wizard.editing(&existing.id));
    assert!(!wizard.busy());
    let result = field(&mut wizard, &fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = result.as_slice() else {
        panic!("missing edit page");
    };
    let second = wizard.edit(&fixture.db, existing.clone())?;
    assert!(matches!(second.as_slice(), [Outcome::Show(other)] if other == key));
    assert_eq!(wizard.cards().len(), 1);
    wizard.cancel(&fixture.db, key)?;
    assert!(!wizard.editing(&existing.id));
    Ok(())
}

#[test]
fn protected_source_and_newly_reserved_target_are_rejected_before_publication() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    wizard.set_protected_roots(vec![fixture.source.clone()])?;
    wizard.add_from(&fixture.db, file(fixture.source.join("起動.exe")))?;
    assert!(field(&mut wizard, &fixture, DRAFT_TASK, "start", "").is_err());
    assert!(!wizard.busy());
    wizard.cancel(&fixture.db, DRAFT_TASK)?;
    wizard.set_protected_roots(Vec::new())?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    wizard.set_protected_roots(vec![fixture.library.join("作品")])?;
    for _ in 0..10 {
        if !wizard.busy() {
            break;
        }
        event(&mut wizard, &fixture, register)?;
    }
    assert!(!wizard.busy());
    assert!(wizard.page(&key).unwrap().error.contains("冲突"));
    assert_eq!(fixture.count()?, 0);
    assert!(!fixture.library.join("作品").exists());
    assert!(fixture.source.join("起動.exe").exists());
    Ok(())
}

#[test]
fn same_reference_directory_with_different_entry_files_is_reserved() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    fs::write(fixture.source.join("別.exe"), b"same directory")?;
    wizard.add_from(&fixture.db, file(fixture.source.join("起動.exe")))?;
    let result = field(&mut wizard, &fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(first)] = result.as_slice() else {
        panic!("missing import page");
    };
    reach_confirm(&mut wizard, &fixture, first)?;
    wizard.add_from(&fixture.db, file(fixture.source.join("別.exe")))?;
    assert!(field(&mut wizard, &fixture, DRAFT_TASK, "start", "").is_err());
    assert_eq!(wdeck_storage::list(&fixture.db)?.len(), 1);
    Ok(())
}

fn move_fixture() -> Result<(Fixture, Vec<PathBuf>)> {
    let mut fixture = Fixture::new()?;
    let downloads = fixture.source.parent().unwrap().join("Downloads");
    fs::create_dir(&downloads)?;
    let game = downloads.join("作品");
    fs::rename(&fixture.source, &game)?;
    fixture.source = game;
    let games = downloads.parent().unwrap().join("Games");
    fs::rename(&fixture.library, &games)?;
    fixture.library = games.clone();
    Ok((fixture, vec![downloads, games]))
}

fn register_original(
    wizard: &mut Workflow,
    fixture: &Fixture,
    single: bool,
) -> Result<Installation> {
    let source = if single {
        file(fixture.source.join("起動.exe"))
    } else {
        folder(fixture.source.clone())
    };
    wizard.add_from(&fixture.db, source)?;
    let out = field(wizard, fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("missing task")
    };
    reach_confirm(wizard, fixture, key)?;
    field(wizard, fixture, key, "confirm", "")?;
    let mut published = None;
    while wizard.busy() {
        for out in event(wizard, fixture, register)? {
            if let Outcome::Published(game) = out {
                published = Some(*game);
            }
        }
    }
    wizard.cancel(&fixture.db, key)?;
    Ok(published.unwrap())
}

#[test]
fn relocation_never_expands_a_single_file_or_uses_an_unapproved_root() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    let game = register_original(&mut wizard, &fixture, true)?;
    assert!(matches!(
        wizard.relocate(&fixture.db, game.clone())?.as_slice(),
        [Outcome::Inform(_)]
    ));
    wizard.set_move_roots(roots)?;
    assert!(matches!(
        wizard.relocate(&fixture.db, game)?.as_slice(),
        [Outcome::Inform(_)]
    ));
    assert!(!wizard.busy() && fixture.source.exists());
    Ok(())
}

#[test]
#[ignore = "uses isolated Linux PID namespace for occupancy checks"]
fn relocate_preserves_installation_id_and_can_cancel_before_move() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let game = register_original(&mut wizard, &fixture, false)?;
    for cancel in [true, false] {
        let out = wizard.relocate(&fixture.db, game.clone())?;
        let [Outcome::Show(key)] = out.as_slice() else {
            panic!("missing relocation")
        };
        assert!(wizard.relocating(&game.id));
        while wizard.busy() {
            event(&mut wizard, &fixture, register)?;
        }
        let page = wizard.page(key).unwrap();
        assert_eq!(page.primary, "confirm", "{}", page.error);
        assert!(!page.accepts(page.revision, "back", ""));
        field(&mut wizard, &fixture, key, "confirm", "")?;
        assert!(fixture.source.exists());
        if cancel {
            wizard.cancel(&fixture.db, key)?;
            while wizard.busy() {
                event(&mut wizard, &fixture, register)?;
            }
            assert!(fixture.source.exists() && !wizard.relocating(&game.id));
        } else {
            field(&mut wizard, &fixture, key, "confirm-move", "")?;
            while wizard.busy() {
                event(&mut wizard, &fixture, register)?;
            }
            assert!(
                !wizard.relocating(&game.id),
                "{}",
                wizard.page(key).unwrap().error
            );
            let data: String = fixture.db.query_row(
                "SELECT data FROM installations WHERE id=?1",
                [game.id.to_string()],
                |r| r.get(0),
            )?;
            let moved: Installation = serde_json::from_str(&data)?;
            assert_eq!(fixture.count()?, 1);
            assert_eq!(moved.origin, game.origin);
            assert_eq!(moved.entry, fixture.library.join("作品/起動.exe"));
            assert!(moved.entry.is_file() && !fixture.source.exists());
        }
    }
    Ok(())
}

#[test]
#[ignore = "uses isolated Linux PID namespace for occupancy checks"]
fn replacement_requires_new_consent_and_source_removal_is_separate() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots.clone())?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    let target = fixture.library.join("作品");
    fs::create_dir(&target)?;
    fs::write(target.join("old"), b"old")?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    let old = wizard.page(&key).unwrap();
    assert!(old.accepts(old.revision, "replace", ""), "{}", old.error);
    drop(wizard);
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    assert!(!wizard
        .page(&key)
        .unwrap()
        .accepts(old.revision, "replace", ""));
    assert!(target.join("old").exists());
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    field(&mut wizard, &fixture, &key, "replace", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(target.join("起動.exe").exists() && !target.join("old").exists());
    assert!(fixture.source.exists());
    let done = wizard.page(&key).unwrap();
    assert_eq!(done.cursor, "close");
    assert!(!done.accepts(done.revision, "trash", ""));
    field(&mut wizard, &fixture, &key, "review-trash", "")?;
    let choice = wizard.page(&key).unwrap();
    wizard.back(&fixture.db, &key)?;
    wizard.field(
        &fixture.db,
        &key,
        choice.revision,
        "trash",
        String::new(),
        register,
    )?;
    assert!(fixture.source.exists() && !wizard.busy());
    field(&mut wizard, &fixture, &key, "review-trash", "")?;
    field(&mut wizard, &fixture, &key, "trash", "")?;
    while wizard.busy() {
        event(&mut wizard, &fixture, register)?;
    }
    assert!(!fixture.source.exists() && target.join("起動.exe").exists());
    assert_eq!(
        fs::read_dir(fixture._temp.path().join(".local/share/Trash/files"))?.count(),
        2
    );
    Ok(())
}

fn start_move(wizard: &mut Workflow, fixture: &Fixture) -> Result<String> {
    wizard.add_from(&fixture.db, folder(fixture.source.clone()))?;
    field(wizard, fixture, DRAFT_TASK, "mode", "3")?;
    let out = field(wizard, fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = out.as_slice() else {
        panic!("expected move draft")
    };
    reach_confirm(wizard, fixture, key)?;
    Ok(key.clone())
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn explicit_move_requires_two_fresh_confirmations_and_preserves_inode() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots.clone())?;
    let key = start_move(&mut wizard, &fixture)?;
    let original = fs::metadata(fixture.source.join("起動.exe"))?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    let page = wizard.page(&key).unwrap();
    assert_eq!(page.primary, "confirm-move");
    assert!(page.note.contains("旧路径将失效"));
    let saved: String = fixture.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key = ?1",
        [&key],
        |row| row.get(0),
    )?;
    let saved: serde_json::Value = serde_json::from_str(&saved)?;
    assert_eq!(saved["step"], "Confirm");
    assert_eq!(saved["mode"], "move");
    assert_eq!(
        wdeck_storage::list(&fixture.db)?[0].state,
        wdeck_storage::JobState::Ready
    );
    let target = fixture.library.join("作品");
    for (prefix, expected) in [("move-source-", &fixture.source), ("move-target-", &target)] {
        let chunks: Vec<_> = page
            .fields
            .iter()
            .filter(|field| field.key.starts_with(prefix))
            .collect();
        assert!(!chunks.is_empty());
        assert!(chunks.iter().all(|field| field.disabled));
        let displayed: String = chunks
            .iter()
            .flat_map(|field| [field.detail.as_str(), field.value.as_str()])
            .collect();
        assert_eq!(displayed, expected.to_string_lossy());
    }
    assert!(!target.exists());
    assert!(!fixture.library.join(".wdeck-staging").exists());

    drop(wizard);
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    assert_eq!(wizard.page(&key).unwrap().primary, "confirm");
    assert!(wizard
        .field(
            &fixture.db,
            &key,
            page.revision,
            "confirm-move",
            String::new(),
            register
        )?
        .is_empty());
    assert!(fixture.source.is_dir());
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "back", "")?;
    assert_eq!(wizard.page(&key).unwrap().primary, "confirm");
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    assert!(matches!(
        event(&mut wizard, &fixture, register)?.as_slice(),
        [Outcome::Published(_)]
    ));
    let moved = fs::metadata(target.join("起動.exe"))?;
    assert_eq!(
        (moved.dev(), moved.ino(), moved.mode()),
        (original.dev(), original.ino(), original.mode())
    );
    assert!(!fixture.source.exists());
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn move_refuses_a_working_directory_and_watched_changes_after_verification() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    fs::create_dir(fixture.source.join("save"))?;
    let nested = fixture.source.join("save/slot.dat");
    fs::write(&nested, b"previous save")?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let key = start_move(&mut wizard, &fixture)?;
    let mut other = Command::new("/bin/sh")
        .args(["-c", "read line || :"])
        .current_dir(&fixture.source)
        .stdin(Stdio::piped())
        .spawn()?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    event(&mut wizard, &fixture, |_, _| {
        panic!("occupied source moved")
    })?;
    assert!(wizard.page(&key).unwrap().error.contains("请先关闭"));
    assert!(fixture.source.is_dir());
    drop(other.stdin.take());
    assert!(other.wait()?.success());

    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    let verified = wizard.events().recv_timeout(Duration::from_secs(5))?;
    fs::write(nested, b"changed after the worker returned")?;
    wizard.handle(&fixture.db, verified, |_, _| panic!("changed source moved"))?;
    assert!(fixture.source.is_dir());
    assert_eq!(fixture.count()?, 0);
    assert!(!fixture.library.join("作品").exists());
    Ok(())
}

#[test]
fn move_reserves_source_paths_on_the_same_disk_and_can_cancel() -> Result<()> {
    let (fixture, roots) = move_fixture()?;
    let mut wizard = fixture.open()?;
    wizard.set_move_roots(roots)?;
    let key = start_move(&mut wizard, &fixture)?;
    wizard.add_from(&fixture.db, file(fixture.source.join("起動.exe")))?;
    assert!(field(&mut wizard, &fixture, DRAFT_TASK, "start", "").is_err());
    assert_eq!(wdeck_storage::list(&fixture.db)?.len(), 1);

    field(&mut wizard, &fixture, &key, "confirm", "")?;
    field(&mut wizard, &fixture, &key, "confirm-move", "")?;
    wizard.cancel(&fixture.db, &key)?;
    for _ in 0..5 {
        if wizard.page(&key).is_none() {
            break;
        }
        event(&mut wizard, &fixture, |_, _| {
            panic!("cancelled move published")
        })?;
    }
    assert!(fixture.source.join("起動.exe").is_file());
    assert!(!fixture.library.join("作品").exists());
    assert!(wizard.page(&key).is_none());
    Ok(())
}

#[test]
fn review_card_can_be_parked_until_next_session_without_deleting_evidence() -> Result<()> {
    let fixture = Fixture::new()?;
    let key;
    {
        let mut wizard = fixture.open()?;
        key = start_copy(&mut wizard, &fixture)?;
        reach_confirm(&mut wizard, &fixture, &key)?;
        field(&mut wizard, &fixture, &key, "confirm", "")?;
        for _ in 0..10 {
            if event(&mut wizard, &fixture, |_, _| {
                anyhow::bail!("fixture index failure")
            })?
            .iter()
            .any(|message| matches!(message, Outcome::Notify(_)))
            {
                break;
            }
        }
    }
    let target = fixture.library.join("作品");
    let retained = fixture._temp.path().join("retained");
    fs::rename(&target, &retained)?;
    fs::create_dir(&target)?;
    fs::write(target.join("foreign.txt"), b"foreign contents")?;
    let mut wizard = fixture.open()?;
    event(&mut wizard, &fixture, register)?;
    assert!(!wizard.busy());
    assert!(wizard.cards().iter().any(|card| card.id == key));
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.cards().iter().all(|card| card.id != key));
    assert!(fixture.open()?.cards().iter().any(|card| card.id == key));
    assert!(retained.join("起動.exe").is_file());
    assert_eq!(fs::read(target.join("foreign.txt"))?, b"foreign contents");
    Ok(())
}

#[test]
fn metadata_worker_stays_busy_after_closing_its_page() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let existing = Installation {
        origin: None,
        id: Uuid::new_v4(),
        name: "existing".into(),
        developer: String::new(),
        root: fixture.source.clone(),
        entry: fixture.source.join("起動.exe"),
        runner: Runner::Proton,
        art: Artwork::default(),
        vndb_work: None,
        vndb_release: None,
    };
    wizard.edit(&fixture.db, existing)?;
    let result = field(&mut wizard, &fixture, DRAFT_TASK, "start", "")?;
    let [Outcome::Show(key)] = result.as_slice() else {
        panic!("missing edit page");
    };
    field(&mut wizard, &fixture, key, "metadata-next", "")?;
    field(&mut wizard, &fixture, key, "local-icon", "")?;
    wizard.select(
        &fixture.db,
        key,
        Pick::Icon,
        file(fixture.source.join("missing-local-image.png")),
    )?;
    assert!(wizard.busy());
    wizard.cancel(&fixture.db, key)?;
    assert!(wizard.busy());
    event(&mut wizard, &fixture, register)?;
    assert!(!wizard.busy());
    Ok(())
}

#[test]
fn closing_done_keeps_the_cleanup_record_until_the_worker_replies() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    let key = start_copy(&mut wizard, &fixture)?;
    reach_confirm(&mut wizard, &fixture, &key)?;
    field(&mut wizard, &fixture, &key, "confirm", "")?;
    for _ in 0..10 {
        if event(&mut wizard, &fixture, register)?
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Published(_)))
        {
            break;
        }
    }
    assert!(wizard.busy());
    wizard.cancel(&fixture.db, &key)?;
    assert!(wizard.cards().iter().all(|card| card.id != key));
    assert!(wizard.page(&key).is_some());
    event(&mut wizard, &fixture, register)?;
    assert!(!wizard.busy());
    assert!(wizard.page(&key).is_none());
    assert_eq!(fixture.count()?, 1);
    assert!(fixture.library.join("作品/起動.exe").is_file());
    Ok(())
}

#[test]
fn reopening_workflow_reconciles_visible_directory_after_registration_rollback() -> Result<()> {
    let fixture = Fixture::new()?;
    let key;
    {
        let mut wizard = fixture.open()?;
        key = start_copy(&mut wizard, &fixture)?;
        reach_confirm(&mut wizard, &fixture, &key)?;
        field(&mut wizard, &fixture, &key, "confirm", "")?;
        for _ in 0..10 {
            let outputs = event(&mut wizard, &fixture, |tx, installation| {
                register(tx, installation)?;
                anyhow::bail!("injected actor transaction failure");
            })?;
            if outputs
                .iter()
                .any(|output| matches!(output, Outcome::Notify(_)))
            {
                break;
            }
        }
        assert!(fixture.library.join("作品/起動.exe").is_file());
        assert_eq!(fixture.count()?, 0);
    }
    let mut wizard = fixture.open()?;
    let outputs = event(&mut wizard, &fixture, register)?;
    assert!(matches!(outputs.as_slice(), [Outcome::Published(_)]));
    assert_eq!(fixture.count()?, 1);
    assert!(wizard.page(&key).is_some());
    Ok(())
}

#[test]
fn only_current_picker_can_replace_selection() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    wizard.add(&fixture.db)?;
    wizard.select(
        &fixture.db,
        DRAFT_TASK,
        Pick::Source,
        folder(fixture.source.clone()),
    )?;
    let page = wizard.page(DRAFT_TASK).unwrap();
    assert_eq!(
        page.fields
            .iter()
            .find(|field| field.key == "pick-source")
            .unwrap()
            .value,
        "尚未选择"
    );
    let result = field(&mut wizard, &fixture, DRAFT_TASK, "pick-source", "")?;
    assert!(matches!(
        result.as_slice(),
        [Outcome::OpenPicker(Pick::Source, _)]
    ));
    wizard.select(
        &fixture.db,
        DRAFT_TASK,
        Pick::Source,
        folder(fixture.source.clone()),
    )?;
    wizard.select(
        &fixture.db,
        DRAFT_TASK,
        Pick::Source,
        folder(Path::new("/unapproved").into()),
    )?;
    let page = wizard.page(DRAFT_TASK).unwrap();
    assert_eq!(
        page.fields
            .iter()
            .find(|field| field.key == "pick-source")
            .unwrap()
            .value,
        "作品"
    );
    Ok(())
}

#[test]
fn applying_library_default_updates_only_an_empty_uncustomized_draft() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut wizard = fixture.open()?;
    wizard.add(&fixture.db)?;
    field(&mut wizard, &fixture, DRAFT_TASK, "mode", "1")?;
    let next = fixture._temp.path().join("next-library");
    let after_selection = fixture._temp.path().join("third-library");
    wizard.set_root(next.clone())?;
    let page = wizard.page(DRAFT_TASK).unwrap();
    assert_eq!(
        page.fields
            .iter()
            .find(|field| field.key == "pick-root")
            .unwrap()
            .value,
        next.to_string_lossy()
    );
    field(&mut wizard, &fixture, DRAFT_TASK, "pick-source", "")?;
    wizard.select(
        &fixture.db,
        DRAFT_TASK,
        Pick::Source,
        folder(fixture.source.clone()),
    )?;
    wizard.set_root(after_selection)?;
    let page = wizard.page(DRAFT_TASK).unwrap();
    assert_eq!(
        page.fields
            .iter()
            .find(|field| field.key == "pick-root")
            .unwrap()
            .value,
        next.to_string_lossy()
    );
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap and an actual synthetic PE and PNG"]
fn sandbox_reads_real_pe_and_caches_png_without_exposing_source_directory() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new()?;
    let pe = PathBuf::from(std::env::var_os("WD_WORKFLOW_TEST_PE").unwrap());
    let picture = PathBuf::from(std::env::var_os("WD_WORKFLOW_TEST_PNG").unwrap());
    let bubblewrap = PathBuf::from(std::env::var_os("WD_TEST_BWRAP").unwrap());
    fs::copy(pe, fixture.source.join("起動.exe"))?;
    let input = fixture.source.join("cover.png");
    fs::copy(picture, &input)?;
    fs::set_permissions(&input, fs::Permissions::from_mode(0o644))?;
    fs::set_permissions(&fixture.art, fs::Permissions::from_mode(0o700))?;
    let mut wizard = fixture.open()?;
    wizard.set_local_backend(Some(wdeck_workflow::LocalBackend {
        bubblewrap,
        worker: PathBuf::from(env!("CARGO_BIN_EXE_wdeck-workflow-metadata")),
    }));
    let key = start_copy(&mut wizard, &fixture)?;
    for _ in 0..10 {
        if wizard
            .page(&key)
            .unwrap()
            .fields
            .iter()
            .any(|field| field.key == "inspect-pe")
        {
            break;
        }
        event(&mut wizard, &fixture, register)?;
    }
    field(&mut wizard, &fixture, &key, "inspect-pe", "")?;
    event(&mut wizard, &fixture, register)?;
    assert!(
        wizard.page(&key).unwrap().error.is_empty(),
        "{:?}",
        wizard.page(&key)
    );
    field(&mut wizard, &fixture, &key, "metadata-next", "")?;
    field(&mut wizard, &fixture, &key, "local-icon", "")?;
    wizard.select(&fixture.db, &key, Pick::Icon, file(input))?;
    event(&mut wizard, &fixture, register)?;
    assert!(
        wizard.page(&key).unwrap().error.is_empty(),
        "{:?}",
        wizard.page(&key)
    );
    assert!(wizard
        .page(&key)
        .unwrap()
        .fields
        .iter()
        .any(|field| field.key == "chosen-icon"));
    assert_eq!(fs::read_dir(&fixture.art)?.count(), 2);
    Ok(())
}

#[test]
#[ignore = "requires Bubblewrap and the actual synthetic PE with multiple icon sizes"]
fn installed_editor_reads_pe_and_applies_multiple_sizes_without_reimporting() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new()?;
    fs::set_permissions(&fixture.art, fs::Permissions::from_mode(0o700))?;
    let pe = PathBuf::from(std::env::var_os("WD_WORKFLOW_TEST_PE").unwrap());
    let entry = fixture.source.join("起動.exe");
    fs::copy(&pe, &entry)?;
    let existing = fixture.installation()?;
    let tx = fixture.db.unchecked_transaction()?;
    register(&tx, &existing)?;
    tx.commit()?;
    let mut wizard = fixture.open()?;
    wizard.set_local_backend(Some(wdeck_workflow::LocalBackend {
        bubblewrap: PathBuf::from(std::env::var_os("WD_TEST_BWRAP").unwrap()),
        worker: PathBuf::from(env!("CARGO_BIN_EXE_wdeck-workflow-metadata")),
    }));
    let key = start_edit(&mut wizard, &fixture, existing.clone())?;
    assert!(wizard.events().is_empty());
    field(&mut wizard, &fixture, &key, "inspect-pe", "")?;
    event(&mut wizard, &fixture, register)?;
    let metadata = wizard.page(&key).unwrap();
    assert!(metadata.error.is_empty(), "{}", metadata.error);
    assert!(metadata
        .fields
        .iter()
        .any(|f| f.key == "pe-name" && f.detail == "wDeck Media Test"));
    assert!(metadata
        .fields
        .iter()
        .any(|f| f.key == "pe-maker" && f.detail == "Fixture Studio"));
    field(&mut wizard, &fixture, &key, "pe-maker", "")?;
    field(&mut wizard, &fixture, &key, "metadata-next", "")?;
    let artwork = wizard.page(&key).unwrap();
    let frame_key = |size: &str| {
        artwork
            .fields
            .iter()
            .find(|f| f.key.starts_with("pe-icon-") && f.label.contains(size))
            .unwrap()
            .key
            .clone()
    };
    let small = frame_key("16 × 16");
    let large = frame_key("64 × 64");
    field(&mut wizard, &fixture, &key, &small, "")?;
    event(&mut wizard, &fixture, register)?;
    let small_artwork = wizard.page(&key).unwrap();
    assert!(small_artwork.error.is_empty(), "{}", small_artwork.error);
    let small_preview = small_artwork.art;
    field(&mut wizard, &fixture, &key, &large, "")?;
    event(&mut wizard, &fixture, register)?;
    let artwork = wizard.page(&key).unwrap();
    assert!(artwork.error.is_empty(), "{}", artwork.error);
    let selected = artwork.art;
    assert!(Path::new(&selected).is_file());
    assert!(Path::new(&small_preview).is_file());
    assert_ne!(selected, small_preview);

    let replaced = fixture.source.join("new-entry.exe");
    fs::copy(&pe, &replaced)?;
    fs::rename(&replaced, &entry)?;
    field(&mut wizard, &fixture, &key, &small, "")?;
    event(&mut wizard, &fixture, register)?;
    let artwork = wizard.page(&key).unwrap();
    assert!(artwork.error.contains("无法读取"));
    assert_eq!(artwork.art, selected);
    drop(wizard);

    let mut reopened = fixture.open()?;
    let artwork = reopened.page(&key).unwrap();
    assert_eq!(artwork.art, selected);
    assert!(!artwork
        .fields
        .iter()
        .any(|field| field.key.starts_with("pe-icon-")));
    assert!(!reopened.busy());
    field(&mut reopened, &fixture, &key, "art-next", "")?;
    let outcomes = field(&mut reopened, &fixture, &key, "confirm", "")?;
    let [Outcome::Published(result)] = outcomes.as_slice() else {
        panic!("expected metadata update");
    };
    assert_eq!(result.art.icon, selected);
    assert_eq!(result.developer, "Fixture Studio");
    assert_eq!(result.id, existing.id);
    assert_eq!(result.root, existing.root);
    assert_eq!(result.entry, existing.entry);
    assert_eq!(result.origin, existing.origin);
    assert_eq!(fixture.count()?, 1);
    assert!(wdeck_storage::list(&fixture.db)?.is_empty());
    Ok(())
}
