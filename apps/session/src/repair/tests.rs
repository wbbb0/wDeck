use super::*;
use rusqlite::Connection;
use std::os::unix::fs::{symlink, PermissionsExt};
use tempfile::TempDir;
use wdeck_storage::{ImportMode, ImportPlan, WorkOptions};
use wdeck_workflow::Installation;

use crate::nup;

#[test]
fn nup_repair_checks_the_file_and_retains_only_a_matching_native_identity() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let mut fixture = Fixture::new()?;
    fs::set_permissions(&fixture.paths.data, fs::Permissions::from_mode(0o700))?;
    let id = 0x0400_0000_0000_1234;
    let install = &mut fixture.record.install;
    install.native_id = Some(id);
    install.runner = Runner::Emulated(PlatformId::Switch2);
    install.entry = "previous.nup".into();
    let next = install.root.join("new.nup");
    db::save(&fixture.db, &fixture.record)?;
    let change = fixture.change(Kind::Entry, next.clone())?;
    for bytes in [
        nup::fixture(id + 1, &[0], &[]),
        nup::fixture(id, &[1], &[]),
        b"fake.nup".to_vec(),
    ] {
        fs::write(&next, &bytes)?;
        assert!(fixture.verify(&change).is_err());
        fixture.remains()?;
    }
    fs::write(&next, nup::fixture(id, &[0, 2], &nup::tlv(5, b"new title")))?;
    let verified = fixture.verify(&change)?;
    fixture.commit(&change, verified.evidence, verified)?;
    let current = db::get(&fixture.db, &fixture.record.id())?.unwrap();
    assert_eq!(current.install.entry, Path::new("new.nup"));
    assert_eq!(current.install.native_id, Some(id));
    assert_eq!(current.install.position_version, 1);
    assert_eq!(current.install.id, fixture.record.install.id);
    assert_eq!(
        fs::read(current.install.root.join("save/data"))?,
        b"game save"
    );
    Ok(())
}

fn pe(machine: u16, flags: u16) -> [u8; 88] {
    let mut image = [0; 88];
    image[..2].copy_from_slice(b"MZ");
    image[60..64].copy_from_slice(&64_u32.to_le_bytes());
    image[64..68].copy_from_slice(b"PE\0\0");
    image[68..70].copy_from_slice(&machine.to_le_bytes());
    image[86..88].copy_from_slice(&flags.to_le_bytes());
    image
}

struct Fixture {
    _temp: TempDir,
    paths: Paths,
    db: Connection,
    record: Record,
    scope: Scope,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().to_owned();
        let data = home.join("data");
        let paths = Paths {
            prefixes: data.join("prefixes"),
            saves: data.join("saves"),
            art: data.join("art"),
            runtime: home.join("run"),
            bin: home.join("bin"),
            platform: home.join("platform"),
            data,
            home: home.clone(),
        };
        fs::create_dir_all(&paths.saves)?;
        fs::set_permissions(&paths.saves, fs::Permissions::from_mode(0o700))?;
        let root = home.join("game");
        fs::create_dir_all(root.join("bin"))?;
        fs::create_dir(root.join("save"))?;
        fs::write(root.join("save/data"), b"game save")?;
        let entry = root.join("launcher.exe");
        fs::write(&entry, pe(0x14c, 2))?;
        fs::write(root.join("bin/game.exe"), pe(0x8664, 2))?;
        let db = paths.database()?;
        wdeck_storage::install_schema(&db)?;
        let library = home.join("Games");
        fs::create_dir(&library)?;
        let plan = ImportPlan {
            source: root,
            library_root: library.clone(),
            destination: None,
            mode: ImportMode::Copy,
        };
        let job = wdeck_storage::create(&db, &plan)?;
        let prepared =
            wdeck_storage::prepare(&job, &WorkOptions::default(), &Cancellation::default())?;
        wdeck_storage::record_prepared(&db, job.id, &prepared)?;
        wdeck_storage::set_destination(
            &db,
            job.id,
            &wdeck_storage::game_destination("OTHER", "game")?,
        )?;
        wdeck_storage::publish(&db, job.id, |tx, published| {
            db::register_workflow(
                tx,
                &Installation {
                    native_id: None,
                    id: job.id,
                    name: "架空游戏".into(),
                    developer: "Fixture".into(),
                    root: published.path.clone(),
                    origin: Some(published.origin.clone()),
                    entry: "launcher.exe".into(),
                    runner: Runner::Proton,
                    art: Default::default(),
                    vndb_work: None,
                    vndb_release: None,
                    category: "OTHER".into(),
                    details: Default::default(),
                    managed: Some(wdeck_workflow::ManagedRoot {
                        root: library.clone(),
                        origin: wdeck_storage::RootIdentity::capture(&library)?,
                    }),
                    position_version: 0,
                },
                None,
            )
        })?;
        let mut record = db::get(&db, &job.id.to_string())?.unwrap();
        record.favorite = true;
        record.last_played = 1618;
        record.options.args = "--test-fixture".into();
        record.options.locale = "ja_JP.UTF-8".into();
        db::save(&db, &record)?;
        let prefix = record.roots(&paths).prefix.unwrap();
        fs::create_dir_all(&prefix)?;
        fs::set_permissions(prefix.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
        fs::write(prefix.join("settings"), b"prefix settings")?;
        let scope = Scope {
            protected: vec![paths.data.clone()],
            directory_install: directory_install(&db, &record)?,
        };
        assert!(scope.directory_install);
        Ok(Self {
            _temp: temp,
            paths,
            db,
            record,
            scope,
        })
    }

    fn change(&self, kind: Kind, path: PathBuf) -> Result<Change> {
        Change::from_selection(
            &self.record,
            kind,
            PickedPath {
                entry_hint: None,
                path,
                directory: kind == Kind::Relocate,
            },
        )
    }

    fn verify(&self, change: &Change) -> Result<Verified> {
        verify(
            &self.paths,
            &self.record,
            change,
            &self.scope,
            &Cancellation::default(),
        )
    }

    fn commit(&self, change: &Change, shown: Evidence, verified: Verified) -> Result<()> {
        commit(&self.db, &self.record, change, &self.scope, shown, verified)
    }

    fn remains(&self) -> Result<()> {
        assert_eq!(
            db::get(&self.db, &self.record.id())?.as_ref(),
            Some(&self.record)
        );
        Ok(())
    }
}

#[test]
fn covering_a_read_keeps_the_inspection_and_its_protection() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let f = Fixture::new()?;
    let id = Uuid::new_v4();
    let request = Uuid::new_v4();
    let mut state = State {
        drafts: HashMap::from([(
            id,
            Draft {
                id,
                owner: pages::GAME,
                client: Some(1),
                kind: Kind::Entry,
                record: f.record.clone(),
                picker: None,
                stage: Stage::Checking,
            },
        )]),
        worker: Some(Worker {
            draft: id,
            request,
            install: f.record.install.id,
            cancel: Cancellation::default(),
        }),
        ..Default::default()
    };
    state.covered(id);
    assert!(state.drafts[&id].belongs_to(pages::GAME, Some(1), f.record.install.id));
    assert!(!state.drafts[&id].belongs_to(Role::Home, Some(1), f.record.install.id));
    assert!(!state.drafts[&id].belongs_to(pages::GAME, Some(2), f.record.install.id));
    assert!(!state.drafts[&id].belongs_to(pages::GAME, Some(1), Uuid::new_v4()));
    assert!(matches!(state.drafts[&id].stage, Stage::Checking));
    assert!(state.blocks(f.record.install.id));
    assert!(!state.blocks(Uuid::new_v4()));
    assert!(!state.accept_completion(id, Uuid::new_v4()));
    assert!(state.accept_completion(id, request));
    assert!(!state.accept_completion(id, request));
    f.remains()
}

#[test]
fn covering_a_confirmation_revokes_it_even_if_the_user_returns_before_completion() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let f = Fixture::new()?;
    let id = Uuid::new_v4();
    let request = Uuid::new_v4();
    let mut state = State {
        drafts: HashMap::from([(
            id,
            Draft {
                id,
                owner: pages::GAME,
                client: Some(1),
                kind: Kind::Entry,
                record: f.record.clone(),
                picker: None,
                stage: Stage::Applying,
            },
        )]),
        worker: Some(Worker {
            draft: id,
            request,
            install: f.record.install.id,
            cancel: Cancellation::default(),
        }),
        ..Default::default()
    };
    state.covered(Uuid::new_v4());
    assert!(!state.worker.as_ref().unwrap().cancel.is_cancelled());
    state.covered(id);
    assert!(matches!(state.drafts[&id].stage, Stage::Error(_)));
    assert!(state.blocks(f.record.install.id));
    assert!(!state.accept_completion(id, request));
    assert!(state.worker.is_none());
    assert!(!state.blocks(f.record.install.id));
    f.remains()
}

#[test]
fn changing_entry_cannot_invalidate_a_registered_save_directory() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let record = &fixture.record;
    let roots = record.roots(&fixture.paths);
    fs::write(roots.game.join("save/slot.sav"), b"progress")?;
    let store = SaveStore::open(&fixture.paths.saves)?;
    let lock = store.lock_for(record.install.id, &roots, record.install.origin.as_ref())?;
    let data = store
        .player(&lock, &roots)?
        .prepare(&Cancellation::default())?;
    let slot = data
        .binds
        .iter()
        .find(|b| b.target == roots.game.join("save"))
        .unwrap()
        .source
        .join("slot.sav");
    drop(lock);
    let exe = roots.game.join("save/play.exe");
    fs::write(&exe, pe(0x8664, 2))?;
    let change = fixture.change(Kind::Entry, exe)?;
    assert_eq!(
        fixture.verify(&change).err().unwrap().to_string(),
        INVALID_SAVES
    );
    fixture.remains()?;
    assert_eq!(fs::read(slot)?, b"progress");
    Ok(())
}

#[test]
fn relocation_and_entry_check_loose_siblings_before_commit() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let game = &fixture.record.install.root;
    fs::write(game.join("Save01.dat"), b"progress")?;
    let change = fixture.change(Kind::Entry, game.join("bin/game.exe"))?;
    let proof = fixture.verify(&change)?;
    std::os::unix::fs::symlink("bin/game.exe", game.join("later"))?;
    assert!(fixture.commit(&change, proof.evidence, proof).is_err());
    fixture.remains()?;
    assert_eq!(
        fixture.verify(&change).err().unwrap().to_string(),
        INVALID_PROJECTION
    );
    let relocated = fixture.paths.home.join("moved");
    fs::rename(game, &relocated)?;
    let change = fixture.change(Kind::Relocate, relocated.clone())?;
    assert_eq!(
        fixture.verify(&change).err().unwrap().to_string(),
        INVALID_PROJECTION
    );
    fixture.remains()?;
    fs::remove_file(relocated.join("later"))?;
    let proof = fixture.verify(&change)?;
    fixture.commit(&change, proof.evidence, proof)?;
    assert_eq!(fs::read(relocated.join("Save01.dat"))?, b"progress");
    Ok(())
}

#[test]
fn replacement_entry_requires_directory_scope_and_preserves_record_options() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let change = fixture.change(
        Kind::Entry,
        fixture.record.install.root.join("bin/game.exe"),
    )?;
    let shown = fixture.verify(&change)?.evidence;
    fixture.commit(&change, shown, fixture.verify(&change)?)?;
    let mut expected = fixture.record.clone();
    expected.install.entry = change.relative()?.into();
    let reopened = fixture.paths.database()?;
    assert_eq!(
        db::get(&reopened, &expected.id())?.as_ref(),
        Some(&expected)
    );
    let prefix = expected.roots(&fixture.paths).prefix.unwrap();
    assert_eq!(fs::read(prefix.join("settings"))?, b"prefix settings");
    assert_eq!(
        fs::read(expected.install.root.join("save/data"))?,
        b"game save"
    );
    Ok(())
}

#[test]
fn relocated_game_releases_library_management_and_keeps_metadata_editable() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let original = &fixture.record.install;
    assert!(original.managed_location());
    let relocated = fixture.paths.home.join("renamed");
    fs::rename(&original.root, &relocated)?;
    let change = fixture.change(Kind::Relocate, relocated.clone())?;
    let shown = fixture.verify(&change)?.evidence;
    fixture.commit(&change, shown, fixture.verify(&change)?)?;
    let current = db::get(&fixture.db, &fixture.record.id())?.unwrap();
    assert_eq!(current.install.root, relocated);
    assert_eq!(current.install.entry, Path::new("launcher.exe"));
    assert_eq!(current.install.position_version, 1);
    assert!(current.install.managed.is_none());
    assert_eq!(current.install.origin, original.origin);
    let tx = fixture.db.unchecked_transaction()?;
    let mut metadata = current.install.clone();
    metadata.name = "改名后仍可编辑".into();
    db::register_workflow(&tx, &metadata, None)?;
    tx.commit()?;
    assert_eq!(
        db::get(&fixture.db, &fixture.record.id())?.unwrap().install,
        metadata
    );
    Ok(())
}

#[test]
fn relocated_native_install_launches_with_its_recorded_working_directory() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let mut fixture = Fixture::new()?;
    let original = &mut fixture.record.install;
    original.runner = Runner::Native;
    original.entry = original.root.join("bin/start.sh");
    fs::write(
        &original.entry,
        b"#!/bin/sh\nprintf launched > launch-marker\n",
    )?;
    fs::set_permissions(&original.entry, fs::Permissions::from_mode(0o700))?;
    let old_root = original.root.clone();
    fixture.record.options.working_dir = "save".into();
    db::save(&fixture.db, &fixture.record)?;
    let relocated = fixture.paths.home.join("new-location");
    fs::rename(old_root, &relocated)?;
    let change = fixture.change(Kind::Relocate, relocated.clone())?;
    let shown = fixture.verify(&change)?.evidence;
    fixture.commit(&change, shown, fixture.verify(&change)?)?;
    let current = db::get(&fixture.db, &fixture.record.id())?.unwrap();
    let install = &current.install;
    let spec = wdeck_launcher::LaunchSpec {
        install_id: install.id,
        install_root: install.root.clone(),
        working_dir: Some(current.options.working_dir.into()),
        entry: install.entry.clone(),
        args: Vec::new(),
        locale: None,
        prefix_root: fixture.paths.prefixes.clone(),
        runner: wdeck_launcher::Runner::Native,
        expected_runtime: None,
        cgroup: None,
    };
    let mut launched =
        wdeck_launcher::launch_checked(&spec, &Default::default(), 1920, 1080, || {
            install
                .verify_origin()
                .then_some(())
                .ok_or(wdeck_launcher::LauncherError::InvalidInstall)
        })?;
    assert!(launched.wait()?.success());
    assert_eq!(fs::read(relocated.join("save/launch-marker"))?, b"launched");
    Ok(())
}

#[test]
fn same_name_copy_and_occupied_old_location_do_not_rebind() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let original = &fixture.record.install;
    let parked = fixture.paths.home.join("parked");
    fs::rename(&original.root, &parked)?;
    let copy = fixture.paths.home.join("outside/game");
    fs::create_dir_all(&copy)?;
    fs::write(
        copy.join("launcher.exe"),
        fs::read(parked.join("launcher.exe"))?,
    )?;
    assert!(fixture
        .verify(&fixture.change(Kind::Relocate, copy)?)
        .is_err());
    fs::create_dir(&original.root)?;
    assert!(fixture
        .verify(&fixture.change(Kind::Relocate, parked)?)
        .is_err());
    fixture.remains()
}

#[test]
fn conflicts_and_busy_store_reject_repair() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let mut fixture = Fixture::new()?;
    let change = fixture.change(
        Kind::Entry,
        fixture.record.install.root.join("bin/game.exe"),
    )?;
    fixture
        .scope
        .protected
        .push(fixture.record.install.root.join("other-library"));
    assert!(fixture.verify(&change).is_err());
    fixture.scope.protected.pop();
    let store = SaveStore::open(&fixture.paths.saves)?;
    let lock = store.lock(fixture.record.install.id)?;
    assert!(fixture.verify(&change).is_err());
    drop(lock);
    fixture.remains()
}

#[test]
fn changed_file_or_record_invalidates_confirmation() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let change = fixture.change(
        Kind::Entry,
        fixture.record.install.root.join("bin/game.exe"),
    )?;
    let shown = fixture.verify(&change)?.evidence;
    let mut changed = pe(0x8664, 2).to_vec();
    changed.extend_from_slice(b"another build during confirmation");
    fs::write(&change.entry, changed)?;
    assert!(fixture
        .commit(&change, shown, fixture.verify(&change)?)
        .is_err());
    fixture.remains()?;
    let mut edited = fixture.record.clone();
    edited.options.args = "--different".into();
    db::save(&fixture.db, &edited)?;
    let verified = fixture.verify(&change)?;
    assert!(fixture
        .commit(&change, verified.evidence, verified)
        .is_err());
    assert_eq!(db::get(&fixture.db, &edited.id())?.as_ref(), Some(&edited));
    Ok(())
}

#[test]
fn entry_or_ancestor_renamed_after_worker_proof_rolls_back_the_record() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let fixture = Fixture::new()?;
    let change = fixture.change(
        Kind::Entry,
        fixture.record.install.root.join("bin/game.exe"),
    )?;
    let verified = fixture.verify(&change)?;
    fs::rename(&change.entry, change.entry.with_file_name("moved.exe"))?;
    assert!(fixture
        .commit(&change, verified.evidence, verified)
        .is_err());
    fixture.remains()?;
    fs::rename(change.entry.with_file_name("moved.exe"), &change.entry)?;
    let verified = fixture.verify(&change)?;
    fs::rename(
        change.entry.parent().unwrap(),
        fixture.record.install.root.join("moved-bin"),
    )?;
    assert!(fixture
        .commit(&change, verified.evidence, verified)
        .is_err());
    fixture.remains()
}

#[test]
fn incompatible_or_linked_entries_and_invalid_working_path_fail_safely() -> Result<()> {
    if !crate::test_process::isolated()? {
        return Ok(());
    }
    let mut fixture = Fixture::new()?;
    let invalid = fixture.record.install.root.join("other.jar");
    fs::write(&invalid, b"PK\x03\x04")?;
    assert!(fixture
        .verify(&fixture.change(Kind::Entry, invalid)?)
        .is_err());
    let linked = fixture.record.install.root.join("link.exe");
    let unlaunchable = fixture.record.install.root.join("unlaunchable.exe");
    for image in [
        b"MZ truncated".as_slice(),
        &pe(0x8664, 0x2002),
        &pe(0xaa64, 2),
        &pe(0x8664, 0),
    ] {
        fs::write(&unlaunchable, image)?;
        assert!(fixture
            .verify(&fixture.change(Kind::Entry, unlaunchable.clone())?)
            .is_err());
        fixture.remains()?;
    }
    symlink("bin/game.exe", &linked)?;
    assert!(fixture
        .verify(&fixture.change(Kind::Entry, linked)?)
        .is_err());
    let change = fixture.change(
        Kind::Entry,
        fixture.record.install.root.join("bin/game.exe"),
    )?;
    fixture.record.options.working_dir = "missing".into();
    assert!(fixture.verify(&change).is_err());
    Ok(())
}
