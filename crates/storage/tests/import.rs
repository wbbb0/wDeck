use anyhow::Result;
use rusqlite::{params, Connection, Transaction};
use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use wdeck_storage::*;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    source: PathBuf,
    library: PathBuf,
    db: Connection,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().to_path_buf();
        let source = root.join("source");
        let library = root.join("library");
        fs::create_dir(&source)?;
        fs::create_dir(&library)?;
        fs::write(source.join("起動.exe"), b"synthetic entry")?;
        fs::create_dir(source.join("save"))?;
        fs::write(source.join("save/記録.dat"), b"synthetic save")?;
        let db = Connection::open(root.join("jobs.sqlite"))?;
        db.execute_batch(
            "PRAGMA synchronous = EXTRA;
            CREATE TABLE installations(id TEXT PRIMARY KEY, path TEXT NOT NULL)",
        )?;
        install_schema(&db)?;
        Ok(Self {
            _temp: temp,
            root,
            source,
            library,
            db,
        })
    }

    fn plan(&self, mode: ImportMode) -> ImportPlan {
        ImportPlan {
            source: self.source.clone(),
            library_root: (mode != ImportMode::Reference).then(|| self.library.clone()),
            destination: None,
            mode,
        }
    }

    fn prepare(&self, mode: ImportMode) -> Result<Job> {
        let job = create(&self.db, &self.plan(mode))?;
        let prepared = prepare(&job, &WorkOptions::default(), &Cancellation::default())?;
        record_prepared(&self.db, job.id, &prepared)
    }

    fn room(&self, job: &Job) -> PathBuf {
        self.library.join(".wdeck-staging").join(job.id.to_string())
    }

    fn count(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT count(*) FROM installations", [], |row| row.get(0))?)
    }
}

fn register(db: &Transaction<'_>, result: &Published) -> Result<()> {
    db.execute(
        "INSERT INTO installations VALUES (?1, ?2)",
        params![result.job_id.to_string(), result.path.to_str().unwrap()],
    )?;
    Ok(())
}

#[test]
fn staged_copy_can_choose_destination_later_and_preview_exact_manifest_file() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let entries = &job.prepared.as_ref().unwrap().entries;
    assert_eq!(entries[0].path, Path::new("起動.exe"));
    let mut data = String::new();
    open_preview(&job, Path::new("save/記録.dat"))?.read_to_string(&mut data)?;
    assert_eq!(data, "synthetic save");
    assert!(open_preview(&job, Path::new("../owner")).is_err());
    let destination = vn_destination("制作組", "作品")?;
    let job = set_destination(&fixture.db, job.id, &destination)?;
    let verified = verify_for_publish(&job, &Cancellation::default())?;
    let result = publish_verified(&fixture.db, job.id, verified, register)?;
    assert_eq!(result.path, fixture.library.join(destination));
    assert_eq!(fixture.count()?, 1);
    assert!(fixture.source.join("起動.exe").is_file());
    let published = load(&fixture.db, job.id)?.unwrap();
    cleanup(&published)?;
    assert!(!fixture.room(&job).exists());
    assert!(result.path.join("save/記録.dat").is_file());
    assert_eq!(publish(&fixture.db, job.id, register)?, result);
    Ok(())
}

#[test]
fn source_changes_and_stale_verification_inhibit_publication() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let job = set_destination(&fixture.db, job.id, Path::new("first"))?;
    let verified = verify_for_publish(&job, &Cancellation::default())?;
    let job = set_destination(&fixture.db, job.id, Path::new("second"))?;
    assert_eq!(
        issue(&publish_verified(&fixture.db, job.id, verified, register).unwrap_err()),
        Issue::Busy
    );
    fs::write(
        fixture.source.join("save/記録.dat"),
        b"changed after preparation",
    )?;
    assert_eq!(
        issue(&publish(&fixture.db, job.id, register).unwrap_err()),
        Issue::SourceChanged
    );
    assert_eq!(fixture.count()?, 0);
    assert!(!fixture.library.join("second").exists());
    Ok(())
}

#[test]
fn empty_target_and_casefold_collision_stay_intact() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    for (target, existing) in [("Game", "Game"), ("CAFÉ", "Cafe\u{301}")] {
        fs::create_dir(fixture.library.join(existing))?;
        set_destination(&fixture.db, job.id, Path::new(target))?;
        assert_eq!(
            issue(&publish(&fixture.db, job.id, register).unwrap_err()),
            Issue::Conflict
        );
        assert_eq!(fs::read_dir(fixture.library.join(existing))?.count(), 0);
    }
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn destination_changed_after_worker_verification_is_rejected_by_actor() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let job = set_destination(&fixture.db, job.id, Path::new("Game"))?;
    let verified = verify_for_publish(&job, &Cancellation::default())?;
    fs::create_dir(fixture.library.join("game"))?;
    let error = publish_verified(&fixture.db, job.id, verified, register).unwrap_err();
    assert_eq!(issue(&error), Issue::Conflict);
    assert!(fixture.library.join("game").is_dir());
    assert!(!fixture.library.join("Game").exists());
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn registration_failure_after_atomic_publish_recovers_one_commit() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let job = set_destination(&fixture.db, job.id, Path::new("Game"))?;
    let result = publish(&fixture.db, job.id, |transaction, result| {
        register(transaction, result)?;
        anyhow::bail!("simulated database failure after registration write")
    });
    assert!(result.is_err());
    assert_eq!(fixture.count()?, 0);
    assert!(fixture.source.exists());
    assert!(fixture.library.join("Game/起動.exe").is_file());
    assert_eq!(
        load(&fixture.db, job.id)?.unwrap().state,
        JobState::Publishing
    );
    assert!(request_cancel(&fixture.db, job.id).is_err());
    let Recovery::Published(published) = recover(&fixture.db, job.id, register)? else {
        panic!("expected recovered publication");
    };
    assert!(published.source_retained);
    assert_eq!(
        recover(&fixture.db, job.id, register)?,
        Recovery::Published(published)
    );
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

#[test]
fn product_policy_refuses_to_create_a_move_job() -> Result<()> {
    let fixture = Fixture::new()?;
    let error = create(&fixture.db, &fixture.plan(ImportMode::Move)).unwrap_err();
    assert_eq!(issue(&error), Issue::Unsupported);
    assert!(fixture.source.is_dir());
    Ok(())
}

#[test]
fn protects_lexical_ancestors_and_physical_file_aliases() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = fixture.source.join("起動.exe");
    let alias = fixture.library.join("alias.exe");
    fs::hard_link(&original, &alias)?;
    for (selected, protected) in [
        (fixture.source.clone(), original.clone()),
        (original.clone(), fixture.source.clone()),
        (alias, original),
    ] {
        assert_eq!(
            issue(
                &check_disjoint(&[selected], &[protected], &Cancellation::default()).unwrap_err()
            ),
            Issue::Conflict
        );
    }
    Ok(())
}

#[test]
fn cancellation_invalidates_prepared_results_and_refuses_replaced_room() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = create(&fixture.db, &fixture.plan(ImportMode::Copy))?;
    let prepared = prepare(&first, &WorkOptions::default(), &Cancellation::default())?;
    let second = fixture.prepare(ImportMode::Copy)?;
    let cancel = request_cancel(&fixture.db, first.id)?;
    assert!(record_prepared(&fixture.db, first.id, &prepared).is_err());
    let relocated = fixture.root.join("relocated");
    let stage = fixture.room(&first);
    fs::rename(&stage, &relocated)?;
    fs::create_dir(&stage)?;
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))?;
    fs::copy(relocated.join("owner"), stage.join("owner"))?;
    fs::write(stage.join("unrelated"), b"sentinel")?;
    assert_eq!(issue(&cleanup(&cancel).unwrap_err()), Issue::Review);
    assert_eq!(fs::read(stage.join("unrelated"))?, b"sentinel");
    fs::rename(&stage, fixture.root.join("unrelated-room"))?;
    fs::rename(&relocated, &stage)?;
    cleanup(&cancel)?;
    let cancelled = finish_cleanup(&fixture.db, cancel.id, cancel.generation)?;
    assert_eq!(cancelled.state, JobState::Cancelled);
    assert!(!stage.exists());
    assert!(fixture.room(&second).join("payload").is_dir());
    assert!(fixture.source.join("起動.exe").is_file());
    Ok(())
}

#[test]
fn copy_rejects_links_and_leaves_originals_when_space_is_insufficient() -> Result<()> {
    let fixture = Fixture::new()?;
    let outsider = fixture.root.join("outside");
    fs::write(&outsider, b"untouched")?;
    symlink(&outsider, fixture.source.join("symlink"))?;
    let job = create(&fixture.db, &fixture.plan(ImportMode::Copy))?;
    assert_eq!(
        issue(&prepare(&job, &WorkOptions::default(), &Cancellation::default()).unwrap_err()),
        Issue::UnsafePath
    );
    fs::remove_file(fixture.source.join("symlink"))?;
    fs::hard_link(&outsider, fixture.source.join("hardlink"))?;
    assert_eq!(
        issue(&prepare(&job, &WorkOptions::default(), &Cancellation::default()).unwrap_err()),
        Issue::UnsafePath
    );
    fs::remove_file(fixture.source.join("hardlink"))?;
    let options = WorkOptions {
        limits: Limits {
            keep_free_bytes: u64::MAX,
            ..Limits::default()
        },
        ..WorkOptions::default()
    };
    assert_eq!(
        issue(&prepare(&job, &options, &Cancellation::default()).unwrap_err()),
        Issue::NoSpace
    );
    cleanup(&request_cancel(&fixture.db, job.id)?)?;
    assert_eq!(fs::read(outsider)?, b"untouched");
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn single_file_reference_uses_database_boundary_and_never_owns_source() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut plan = fixture.plan(ImportMode::Reference);
    plan.source = fixture.source.join("起動.exe");
    let job = create(&fixture.db, &plan)?;
    let prepared = prepare(&job, &WorkOptions::default(), &Cancellation::default())?;
    record_prepared(&fixture.db, job.id, &prepared)?;
    let failure = publish(&fixture.db, job.id, |transaction, result| {
        register(transaction, result)?;
        anyhow::bail!("index transaction rollback")
    });
    assert!(failure.is_err());
    assert_eq!(fixture.count()?, 0);
    assert_eq!(load(&fixture.db, job.id)?.unwrap().state, JobState::Ready);
    let result = publish(&fixture.db, job.id, register)?;
    assert_eq!(result.path, plan.source);
    cleanup(&request_cancel(&fixture.db, job.id)?)?;
    assert!(result.path.is_file());
    assert_eq!(fixture.count()?, 1);
    Ok(())
}

use std::os::unix::fs::PermissionsExt;
