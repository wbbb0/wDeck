use anyhow::Result;
use rusqlite::{params, Connection, Transaction};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{symlink, MetadataExt};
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
            library_root: self.library.clone(),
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
fn single_file_selection_survives_reopen_and_retry_without_traversing_replacement_directory(
) -> Result<()> {
    let cancel = Cancellation::default();
    for (mode, name) in [
        (ImportMode::Copy, "selected.exe"),
        (ImportMode::Copy, "selected.nup"),
        (ImportMode::ExtractRar, "selected.part1.rar"),
    ] {
        let fixture = Fixture::new()?;
        let selected = fixture.source.join(name);
        let original = fixture.root.join("original-selected");
        fs::write(&selected, b"selected data")?;
        let plan = ImportPlan {
            source: selected.clone(),
            ..fixture.plan(mode)
        };
        let creation =
            prepare_job_creation_with_source_kind(plan.clone(), None, Some(SourceKind::File))?;
        assert_eq!(creation.source_kind(), Some(SourceKind::File));
        let job = create_prepared_idempotent(&fixture.db, uuid::Uuid::new_v4(), creation)?;
        set_destination(&fixture.db, job.id, Path::new("OTHER/new-target"))?;
        fs::rename(&selected, &original)?;
        fs::create_dir_all(selected.join("private"))?;
        fs::write(
            selected.join("private/unselected.exe"),
            b"must never be traversed",
        )?;
        let db = Connection::open(fixture.root.join("jobs.sqlite"))?;
        let mut job = load(&db, job.id)?.unwrap();
        let options = WorkOptions {
            progress: Some(std::sync::Arc::new(|_| {
                panic!("preparation traversed the replacement")
            })),
            ..WorkOptions::default()
        };
        for _ in 0..2 {
            assert_eq!(job.source_kind, Some(SourceKind::File));
            assert_eq!(
                issue(&prepare(&job, &options, &cancel).unwrap_err()),
                Issue::SourceChanged
            );
            assert!(!fixture.library.join(".wdeck-staging").exists());
            record_failure(&db, job.id, job.generation, Issue::SourceChanged)?;
            job = begin_attempt(&db, job.id)?;
        }
        let plan = &job.plan;
        let unscoped = prepare_job_creation(plan.clone(), None)?;
        assert_eq!(
            create_prepared_idempotent(&db, job.id, unscoped)?.source_kind,
            Some(SourceKind::File)
        );
        let preview = preview_import_with_source_kind(
            &selected,
            &fixture.library,
            &MoveRoots::default(),
            true,
            Some(SourceKind::File),
            &cancel,
        );
        assert_eq!(
            preview.blocked(mode),
            Some(PlanBlock::Source(Issue::SourceChanged))
        );
        assert_eq!(preview.source_bytes, None);
        fs::rename(&selected, fixture.root.join("outside-selection"))?;
        fs::rename(&original, &selected)?;
        if mode != ImportMode::ExtractRar {
            let prepared = prepare(&job, &WorkOptions::default(), &cancel)?;
            assert!(!prepared.source_is_directory());
            assert_eq!(
                prepared
                    .entries
                    .iter()
                    .map(|entry| entry.path.as_path())
                    .collect::<Vec<_>>(),
                [Path::new(name)]
            );
        }
    }
    Ok(())
}

#[test]
fn legacy_scope_binding_requires_compatible_evidence() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let job = set_destination(&fixture.db, job.id, Path::new("OTHER/Game"))?;
    assert_eq!(job.source_kind, None);
    assert_eq!(
        issue(&bind_source_kind(&fixture.db, job.id, SourceKind::File).unwrap_err()),
        Issue::SourceChanged
    );
    let job = bind_source_kind(&fixture.db, job.id, SourceKind::Directory)?;
    assert_eq!(
        load(&fixture.db, job.id)?.unwrap().source_kind,
        Some(SourceKind::Directory)
    );
    assert_eq!(
        issue(&bind_source_kind(&fixture.db, job.id, SourceKind::File).unwrap_err()),
        Issue::SourceChanged
    );
    fs::rename(&job.plan.source, fixture.root.join("old-source"))?;
    fs::write(&job.plan.source, b"same name, narrower type")?;
    assert_eq!(
        issue(
            &verify_for_publish(&job, &Cancellation::default())
                .err()
                .unwrap()
        ),
        Issue::SourceChanged
    );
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
    let destination = game_destination("VN", "作品")?;
    let job = set_destination(&fixture.db, job.id, &destination)?;
    let verified = verify_for_publish(&job, &Cancellation::default())?;
    let result = publish_verified(&fixture.db, job.id, verified, register)?;
    assert_eq!(result.path, fixture.library.join(destination));
    assert_eq!(result.origin, RootIdentity::capture(&result.path)?);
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
    let job = set_destination(&fixture.db, job.id, Path::new("OTHER/first"))?;
    let verified = verify_for_publish(&job, &Cancellation::default())?;
    let job = set_destination(&fixture.db, job.id, Path::new("OTHER/second"))?;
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
    assert!(!fixture.library.join("OTHER/second").exists());
    Ok(())
}

#[test]
fn conflict_preflight_avoids_rereading_source_until_replacement_is_confirmed() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let job = set_destination(&fixture.db, job.id, Path::new("OTHER/Game"))?;
    fs::create_dir_all(fixture.library.join("OTHER/Game"))?;
    fs::write(fixture.source.join("save/記録.dat"), b"after prepare")?;
    // Opening the payload before checking the destination would return
    // SourceChanged here. Neither early response authorizes a rename.
    let cancel = Cancellation::default();
    assert_eq!(
        issue(&verify_for_publish(&job, &cancel).err().unwrap()),
        Issue::Conflict
    );
    fs::remove_dir(fixture.library.join("OTHER/Game"))?;
    assert_eq!(
        issue(&verify_for_publish(&job, &cancel).err().unwrap()),
        Issue::SourceChanged
    );
    assert!(fixture.room(&job).is_dir());
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn empty_target_and_casefold_collision_stay_intact() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    for (target, existing) in [("Game", "Game"), ("CAFÉ", "Cafe\u{301}")] {
        fs::create_dir_all(fixture.library.join("OTHER").join(existing))?;
        set_destination(&fixture.db, job.id, &game_destination("OTHER", target)?)?;
        assert_eq!(
            issue(&publish(&fixture.db, job.id, register).unwrap_err()),
            Issue::Conflict
        );
        assert_eq!(
            fs::read_dir(fixture.library.join("OTHER").join(existing))?.count(),
            0
        );
    }
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn destination_changed_after_worker_verification_is_rejected_by_actor() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let job = set_destination(&fixture.db, job.id, Path::new("OTHER/Game"))?;
    let verified = verify_for_publish(&job, &Cancellation::default())?;
    fs::create_dir_all(fixture.library.join("OTHER/game"))?;
    let error = publish_verified(&fixture.db, job.id, verified, register).unwrap_err();
    assert_eq!(issue(&error), Issue::Conflict);
    assert!(fixture.library.join("OTHER/game").is_dir());
    assert!(!fixture.library.join("OTHER/Game").exists());
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn registration_failure_after_atomic_publish_recovers_one_commit() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let job = set_destination(&fixture.db, job.id, Path::new("OTHER/Game"))?;
    let result = publish(&fixture.db, job.id, |transaction, result| {
        register(transaction, result)?;
        anyhow::bail!("simulated database failure after registration write")
    });
    assert!(result.is_err());
    assert_eq!(fixture.count()?, 0);
    assert!(fixture.source.exists());
    assert!(fixture.library.join("OTHER/Game/起動.exe").is_file());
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

fn move_plan(source_root: &Path, library: &Path) -> Result<(ImportPlan, MoveRoots)> {
    fs::create_dir(source_root)?;
    let source = source_root.join("fixture");
    fs::create_dir(&source)?;
    fs::write(source.join("start.exe"), b"synthetic entry")?;
    fs::create_dir_all(library.join("OTHER"))?;
    let roots = MoveRoots::new(vec![source_root.to_path_buf(), library.to_path_buf()])?;
    Ok((
        ImportPlan {
            source,
            library_root: library.to_path_buf(),
            destination: Some("OTHER/Moved".into()),
            mode: ImportMode::Move,
        },
        roots,
    ))
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn explicit_replacement_is_bound_to_the_reviewed_directory_and_recovers() -> Result<()> {
    for mode in [ImportMode::Copy, ImportMode::Move] {
        let fixture = Fixture::new()?;
        let library = fixture.root.join("Games");
        let (mut plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
        let target = library.join("OTHER/Moved");
        let old = target.join("old.txt");
        fs::create_dir(&target)?;
        fs::write(&old, b"original")?;
        plan.mode = mode;
        let cancel = Cancellation::default();
        let options = WorkOptions::default();
        let job = if mode == ImportMode::Move {
            let job = create_move_idempotent(&fixture.db, uuid::Uuid::new_v4(), &plan, &roots)?;
            let prepared = prepare_move(&job, &options, &cancel, &[], &roots)?;
            record_prepared(&fixture.db, job.id, &prepared)?
        } else {
            let job = create(&fixture.db, &plan)?;
            let prepared = prepare(&job, &options, &cancel)?;
            record_prepared(&fixture.db, job.id, &prepared)?
        };
        assert!(cleanup_sources(&job, &roots).is_empty());
        let result = if mode == ImportMode::Move {
            verify_move_for_publish(&job, &cancel, &[], &roots)
        } else {
            verify_for_publish(&job, &cancel)
        };
        assert_eq!(issue(&result.err().unwrap()), Issue::Conflict);
        assert!(replacement_candidate(&job, &cancel, std::slice::from_ref(&old), &roots).is_err());
        let approval = replacement_candidate(&job, &cancel, &[], &roots)?;
        assert_eq!(approval.path, target);
        assert_eq!(approval.bytes, 8);
        assert!(!approval.backup.exists());
        fs::write(&old, b"new data")?;
        assert!(verify_replacement(&job, &cancel, &[], &roots, &approval).is_err());
        let approval = replacement_candidate(&job, &cancel, &[], &roots)?;
        let verified = verify_replacement(&job, &cancel, &[], &roots, &approval)?;
        fs::write(&old, b"newest")?;
        assert!(publish_verified(&fixture.db, job.id, verified, register).is_err());
        assert_eq!(fs::read(&old)?, b"newest");
        assert!(!approval.backup.exists());
        let approval = replacement_candidate(&job, &cancel, &[], &roots)?;
        let verified = verify_replacement(&job, &cancel, &[], &roots, &approval)?;
        assert!(
            publish_verified(&fixture.db, job.id, verified, |_, _| anyhow::bail!(
                "index failed"
            ))
            .is_err()
        );
        assert_eq!(fs::read(approval.backup.join("old.txt"))?, b"newest");
        assert_eq!(plan.source.exists(), mode == ImportMode::Copy);
        assert!(!old.exists());
        assert!(target.join("start.exe").is_file());
        assert!(matches!(
            recover(&fixture.db, job.id, register)?,
            Recovery::Published(_)
        ));
        assert_eq!(fixture.count()?, 1);
        assert_eq!(fs::read(approval.backup.join("old.txt"))?, b"newest");
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn trash_after_copy_is_exact_reversible_and_refuses_changed_files() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for case in [
        "file",
        "directory",
        "changed-source",
        "changed-target",
        "linked-trash",
        "writable-trash",
    ] {
        let fixture = Fixture::new()?;
        let library = fixture.root.join("Games");
        let (mut plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
        let entry = plan.source.join("start.exe");
        let other = plan.source.join("file 2.txt");
        fs::write(&other, b"sibling")?;
        plan.mode = ImportMode::Copy;
        if case == "file" {
            plan.source = entry.clone();
        }
        let cancel = Cancellation::default();
        let job = create(&fixture.db, &plan)?;
        let prepared = prepare(&job, &WorkOptions::default(), &cancel)?;
        record_prepared(&fixture.db, job.id, &prepared)?;
        let result = publish(&fixture.db, job.id, register)?;
        let job = load(&fixture.db, job.id)?.unwrap();
        cleanup(&job)?;
        assert_eq!(cleanup_sources(&job, &roots), [plan.source.clone()]);
        assert!(cleanup_sources(&job, &MoveRoots::default()).is_empty());
        assert!(trash_sources(&job, &cancel, std::slice::from_ref(&entry), &roots).is_err());
        assert!(entry.is_file());
        let system_trash = fixture.root.join(".local/share/Trash");
        if matches!(case, "file" | "writable-trash") {
            for name in ["files", "info"] {
                fs::create_dir_all(system_trash.join(name))?;
                fs::set_permissions(
                    system_trash.join(name),
                    fs::Permissions::from_mode(if case == "file" { 0o755 } else { 0o775 }),
                )?;
            }
            fs::set_permissions(&system_trash, fs::Permissions::from_mode(0o755))?;
        }
        match case {
            "changed-source" => fs::write(&entry, b"changed entry")?,
            "changed-target" => fs::write(result.path.join("start.exe"), b"changed entry")?,
            "linked-trash" => symlink(&fixture.library, fixture.root.join(".local"))?,
            _ => {}
        }
        let removed = trash_sources(&job, &cancel, std::slice::from_ref(&result.path), &roots);
        if matches!(
            case,
            "changed-source" | "changed-target" | "linked-trash" | "writable-trash"
        ) {
            assert!(removed.is_err());
            assert!(entry.is_file());
            assert!(other.is_file());
            continue;
        }
        let recycle = removed?;
        if case == "file" {
            assert_eq!(fs::metadata(&recycle)?.mode() & 0o777, 0o755);
        }
        let saved = fs::read_dir(&recycle)?.next().unwrap()?.path();
        assert!(!entry.exists());
        assert_eq!(other.exists(), case == "file");
        assert_eq!(
            fs::read(if case == "file" {
                saved
            } else {
                saved.join("start.exe")
            })?,
            b"synthetic entry"
        );
        let info = fs::read_dir(recycle.parent().unwrap().join("info"))?
            .next()
            .unwrap()?
            .path();
        assert!(fs::read_to_string(info)?.contains(&format!("Path={}\n", plan.source.display())));
        assert_eq!(fs::read(result.path.join("start.exe"))?, b"synthetic entry");
        assert!(trash_sources(&job, &cancel, &[], &roots).is_err());
    }
    Ok(())
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn change_in_published_payload_during_source_hash_keeps_source() -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let fixture = Fixture::new()?;
    let library = fixture.root.join("Games");
    let (mut plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
    plan.mode = ImportMode::Copy;
    let source = plan.source.join("data.bin");
    fs::File::create(&source)?.set_len(4 * 1024 * 1024)?;
    let job = create(&fixture.db, &plan)?;
    let cancel = Cancellation::default();
    let prepared = prepare(&job, &WorkOptions::default(), &cancel)?;
    record_prepared(&fixture.db, job.id, &prepared)?;
    let published = publish(&fixture.db, job.id, register)?;
    let job = load(&fixture.db, job.id)?.unwrap();
    let target = published.path.join("start.exe");
    let name = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    let mut watch = unsafe { fs::File::from_raw_fd(fd) };
    assert!(
        unsafe { libc::inotify_add_watch(watch.as_raw_fd(), name.as_ptr(), libc::IN_ACCESS) } >= 0
    );
    let writer = std::thread::spawn(move || -> Result<()> {
        let mut poll = libc::pollfd {
            fd: watch.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 10_000) }, 1);
        assert_ne!(watch.read(&mut [0; 256])?, 0);
        fs::write(target, b"a different exe")?;
        Ok(())
    });
    let result = trash_sources(&job, &cancel, &[], &roots);
    writer.join().unwrap()?;
    assert_eq!(issue(&result.unwrap_err()), Issue::SourceChanged);
    assert_eq!(fs::read(plan.source.join("start.exe"))?, b"synthetic entry");
    Ok(())
}

#[test]
fn move_review_rechecks_or_abandons_without_replaying_a_rename() -> Result<()> {
    for scenario in ["unmoved", "moved", "replaced"] {
        let fixture = Fixture::new()?;
        let library = fixture.root.join("Games");
        let (plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
        let target = library.join("OTHER/Moved");
        let job = create_move_idempotent(&fixture.db, uuid::Uuid::new_v4(), &plan, &roots)?;
        let prepared = prepare_move(
            &job,
            &WorkOptions::default(),
            &Cancellation::default(),
            &[],
            &roots,
        )?;
        let job = record_prepared(&fixture.db, job.id, &prepared)?;
        assert!(recheck_move(&fixture.db, job.id).is_err());
        assert!(abandon_unmoved(&fixture.db, job.id).is_err());
        fixture.db.execute(
            "UPDATE storage_jobs SET state = ?1 WHERE id = ?2",
            params![
                serde_json::to_string(&JobState::Review)?,
                job.id.to_string()
            ],
        )?;
        if scenario == "moved" {
            fs::rename(&plan.source, &target)?;
            assert!(abandon_unmoved(&fixture.db, job.id).is_err());
            assert_eq!(
                recheck_move(&fixture.db, job.id)?.state,
                JobState::Publishing
            );
            assert!(matches!(
                recover(&fixture.db, job.id, register)?,
                Recovery::Published(_)
            ));
            assert!(!plan.source.exists());
            assert!(target.join("start.exe").is_file());
            continue;
        }
        fs::create_dir(&target)?;
        fs::write(target.join("other"), b"unrelated")?;
        assert_eq!(
            recheck_move(&fixture.db, job.id)?.state,
            JobState::Publishing
        );
        assert_eq!(recover(&fixture.db, job.id, register)?, Recovery::Review);
        if scenario == "replaced" {
            fs::rename(&plan.source, fixture.root.join("other"))?;
            fs::create_dir(&plan.source)?;
            assert!(abandon_unmoved(&fixture.db, job.id).is_err());
            assert_eq!(load(&fixture.db, job.id)?.unwrap().state, JobState::Review);
        } else {
            abandon_unmoved(&fixture.db, job.id)?;
            assert_eq!(
                load(&fixture.db, job.id)?.unwrap().state,
                JobState::Cancelled
            );
            assert!(plan.source.join("start.exe").is_file());
        }
        assert_eq!(fs::read(target.join("other"))?, b"unrelated");
        assert_eq!(fixture.count()?, 0);
    }
    Ok(())
}

#[test]
fn cross_mount_move_refuses_and_does_not_stage_a_copy() -> Result<()> {
    let fixture = Fixture::new()?;
    let second_mount = Path::new("/run/lock");
    if RootIdentity::capture(second_mount).is_err()
        || fs::metadata(second_mount)?.dev() == fs::metadata(&fixture.root)?.dev()
    {
        eprintln!("cross-mount fixture needs a separate local /run/lock");
        return Ok(());
    }
    let other = tempfile::tempdir_in(second_mount)?;
    let library = other.path().join("Games");
    let (plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
    let job = create_move_idempotent(&fixture.db, uuid::Uuid::new_v4(), &plan, &roots)?;
    let error = prepare_move(
        &job,
        &WorkOptions::default(),
        &Cancellation::default(),
        &[],
        &roots,
    )
    .unwrap_err();
    assert_eq!(issue(&error), Issue::Unsupported);
    assert!(error.to_string().contains("choose copy"));
    assert!(plan.source.join("start.exe").is_file());
    assert_eq!(fs::read_dir(&library)?.count(), 1);
    assert_eq!(fs::read_dir(library.join("OTHER"))?.count(), 0);
    Ok(())
}

#[test]
fn move_refuses_a_directory_containing_a_steam_library() -> Result<()> {
    let fixture = Fixture::new()?;
    let library = fixture.root.join("Games");
    let (plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
    let steam = plan.source.join("SteamLibrary/steamapps/common");
    fs::create_dir_all(&steam)?;
    let job = create_move_idempotent(&fixture.db, uuid::Uuid::new_v4(), &plan, &roots)?;
    let error = prepare_move(
        &job,
        &WorkOptions::default(),
        &Cancellation::default(),
        &[],
        &roots,
    )
    .unwrap_err();
    assert_eq!(issue(&error), Issue::UnsafePath);
    assert!(steam.is_dir());
    assert_eq!(fs::read_dir(&library)?.count(), 1);
    assert_eq!(fs::read_dir(library.join("OTHER"))?.count(), 0);
    Ok(())
}

#[test]
#[ignore = "requires an isolated unprivileged Linux PID namespace for /proc occupancy checks"]
fn approved_move_recovery_registers_after_rename_and_never_replays_rename() -> Result<()> {
    let fixture = Fixture::new()?;
    let library = fixture.root.join("Games");
    let (plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
    let original = fs::metadata(plan.source.join("start.exe"))?;
    let job = create_move_idempotent(&fixture.db, uuid::Uuid::new_v4(), &plan, &roots)?;
    let cancel = Cancellation::default();
    let prepared = prepare_move(&job, &WorkOptions::default(), &cancel, &[], &roots)?;
    let job = record_prepared(&fixture.db, job.id, &prepared)?;
    assert!(verify_for_publish(&job, &cancel).is_err());

    fixture.db.execute(
        "UPDATE storage_jobs SET state = ?1 WHERE id = ?2",
        params![
            serde_json::to_string(&JobState::Publishing)?,
            job.id.to_string()
        ],
    )?;
    assert_eq!(recover(&fixture.db, job.id, register)?, Recovery::Ready);
    assert!(plan.source.is_dir());
    assert!(!library.join("OTHER/Moved").exists());

    let verified = verify_move_for_publish(&job, &cancel, &[], &roots)?;
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(
        issue(&publish_verified(&fixture.db, job.id, verified, register).unwrap_err()),
        Issue::Review
    );
    assert!(plan.source.is_dir());
    assert!(!library.join("OTHER/Moved").exists());

    let verified = verify_move_for_publish(&job, &cancel, &[], &roots)?;
    let occupied = library.join("OTHER/moved");
    fs::create_dir(&occupied)?;
    fs::write(occupied.join("sentinel"), b"existing target")?;
    assert_eq!(
        issue(&publish_verified(&fixture.db, job.id, verified, register).unwrap_err()),
        Issue::Conflict
    );
    assert!(plan.source.is_dir());
    assert_eq!(fs::read(occupied.join("sentinel"))?, b"existing target");
    fs::remove_file(occupied.join("sentinel"))?;
    fs::remove_dir(&occupied)?;

    let verified = verify_move_for_publish(&job, &cancel, &[], &roots)?;
    let error = publish_verified(&fixture.db, job.id, verified, |tx, published| {
        register(tx, published)?;
        anyhow::bail!("index failure after physical rename")
    })
    .unwrap_err();
    assert!(error.to_string().contains("index failure"));
    assert!(!plan.source.exists());
    assert_eq!(fixture.count()?, 0);
    let target = library.join("OTHER/Moved");
    let moved = fs::metadata(target.join("start.exe"))?;
    assert_eq!((original.dev(), original.ino()), (moved.dev(), moved.ino()));
    assert_eq!(
        load(&fixture.db, job.id)?.unwrap().state,
        JobState::Publishing
    );
    let Recovery::Published(published) = recover(&fixture.db, job.id, register)? else {
        panic!("move was not registered after recovery");
    };
    assert_eq!(published.path, target);
    assert!(!published.source_retained);
    assert_eq!(
        recover(&fixture.db, job.id, register)?,
        Recovery::Published(published)
    );
    assert_eq!(fixture.count()?, 1);
    assert_eq!(fs::read_dir(library)?.count(), 1);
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
fn selected_file_is_the_only_payload_and_survives_source_removal() -> Result<()> {
    for (name, kind) in [
        ("only.ExE", EntryKind::WindowsExe),
        ("only.NuP", EntryKind::Nup),
    ] {
        let fixture = Fixture::new()?;
        let source = fixture.source.join(name);
        fs::write(&source, b"selected")?;
        let plan = ImportPlan {
            source: source.clone(),
            destination: Some(game_destination("OTHER", "Standalone")?),
            ..fixture.plan(ImportMode::Copy)
        };
        let job = create(&fixture.db, &plan)?;
        let prepared = prepare(&job, &WorkOptions::default(), &Cancellation::default())?;
        assert_eq!(prepared.files().collect::<Vec<_>>(), [Path::new(name)]);
        record_prepared(&fixture.db, job.id, &prepared)?;
        let result = publish(&fixture.db, job.id, register)?;
        assert_eq!(result.path, fixture.library.join("OTHER/Standalone"));
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].path, Path::new(name));
        assert_eq!(result.entries[0].kind, kind);
        assert!(directory_registration(&fixture.db, job.id, &result.origin)?);
        assert_eq!(fs::read_dir(&result.path)?.count(), 1);
        assert_eq!(fs::read(&source)?, b"selected");
        fs::remove_file(source)?;
        assert_eq!(fs::read(result.path.join(name))?, b"selected");
    }
    Ok(())
}

#[test]
fn plan_requires_a_library_and_a_classified_destination_before_publication() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut plan = fixture.plan(ImportMode::Copy);
    let mut missing = serde_json::to_value(&plan)?;
    missing.as_object_mut().unwrap().remove("library_root");
    assert!(serde_json::from_value::<ImportPlan>(missing).is_err());
    let job = fixture.prepare(ImportMode::Copy)?;
    assert_eq!(
        issue(&publish(&fixture.db, job.id, register).unwrap_err()),
        Issue::UnsafePath
    );
    for invalid in [
        "Game",
        "unknown/Game",
        "OTHER/Game/child",
        "OTHER//Game",
        "OTHER/.hidden",
        "OTHER/steamapps",
        "OTHER/..",
        "/OTHER/Game",
    ] {
        plan.destination = Some(invalid.into());
        assert_eq!(
            issue(&create(&fixture.db, &plan).unwrap_err()),
            Issue::UnsafePath
        );
        assert_eq!(
            issue(&set_destination(&fixture.db, job.id, Path::new(invalid)).unwrap_err()),
            Issue::UnsafePath
        );
    }
    assert_eq!(load(&fixture.db, job.id)?.unwrap(), job);
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn a_prepared_move_cannot_be_published_as_a_copy() -> Result<()> {
    let fixture = Fixture::new()?;
    let library = fixture.root.join("Games");
    let (plan, roots) = move_plan(&fixture.root.join("Downloads"), &library)?;
    let job = create_move_idempotent(&fixture.db, uuid::Uuid::new_v4(), &plan, &roots)?;
    let cancel = Cancellation::default();
    let prepared = prepare_move(&job, &WorkOptions::default(), &cancel, &[], &roots)?;
    let mut job = record_prepared(&fixture.db, job.id, &prepared)?;
    job.plan.mode = ImportMode::Copy;
    assert_eq!(
        issue(&verify_for_publish(&job, &cancel).err().unwrap()),
        Issue::Review
    );
    assert!(plan.source.join("start.exe").is_file());
    assert!(!library.join("OTHER/Moved").exists());
    Ok(())
}

#[test]
fn copy_never_adopts_or_overwrites_its_source_even_inside_the_library() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.library = fixture.root.join("Games");
    let category = fixture.library.join("VN");
    let game = category.join("Game");
    fs::create_dir_all(&game)?;
    fs::write(game.join("start.exe"), b"original")?;
    let roots = MoveRoots::new(vec![fixture.library.clone()])?;
    for source in [&game, &category] {
        let plan = ImportPlan {
            source: source.clone(),
            destination: Some(game_destination("VN", "Game")?),
            ..fixture.plan(ImportMode::Copy)
        };
        let job = create(&fixture.db, &plan)?;
        let cancel = Cancellation::default();
        let prepared = prepare(&job, &WorkOptions::default(), &cancel)?;
        let job = record_prepared(&fixture.db, job.id, &prepared)?;
        assert!(replacement_candidate(&job, &cancel, &[], &roots).is_err());
        assert_eq!(
            issue(&publish(&fixture.db, job.id, register).unwrap_err()),
            Issue::Conflict
        );
        if source == category.as_path() {
            set_destination(&fixture.db, job.id, Path::new("VN/Other"))?;
            assert_eq!(
                issue(&publish(&fixture.db, job.id, register).unwrap_err()),
                Issue::Conflict
            );
            assert!(!category.join("Other").exists());
        }
        cleanup(&request_cancel(&fixture.db, job.id)?)?;
    }
    assert_eq!(fs::read(game.join("start.exe"))?, b"original");
    assert_eq!(fixture.count()?, 0);
    Ok(())
}

#[test]
fn replaced_library_directory_is_refused_before_staging_or_cleanup() -> Result<()> {
    let fixture = Fixture::new()?;
    let job = fixture.prepare(ImportMode::Copy)?;
    let pending = create(&fixture.db, &fixture.plan(ImportMode::Copy))?;
    let old_origin = RootIdentity::capture(&fixture.library)?;
    assert_eq!(job.target_root, Some(old_origin.clone()));
    let held = fs::File::open(&fixture.library)?;
    let old_library = fixture.root.join("relocated-library");
    fs::rename(&fixture.library, &old_library)?;
    fs::create_dir(&fixture.library)?;
    assert_eq!(old_origin, RootIdentity::capture(&old_library)?);
    assert_eq!(
        old_origin,
        RootIdentity::from_dir(&wdeck_storage::fs::Dir::from_file(held)?)?
    );
    assert_ne!(old_origin, RootIdentity::capture(&fixture.library)?);
    let serialized = serde_json::to_string(&old_origin)?;
    assert_eq!(
        old_origin,
        serde_json::from_str::<RootIdentity>(&serialized)?
    );
    assert_eq!(
        issue(&prepare(&pending, &WorkOptions::default(), &Cancellation::default()).unwrap_err()),
        Issue::Review
    );
    let cancelling = request_cancel(&fixture.db, job.id)?;
    assert_eq!(issue(&cleanup(&cancelling).unwrap_err()), Issue::Review);
    assert!(!fixture.library.join(".wdeck-staging").exists());
    assert!(old_library
        .join(".wdeck-staging")
        .join(job.id.to_string())
        .is_dir());
    Ok(())
}

#[test]
fn protected_installation_rejects_staging_inside_it_but_allows_library_parent() -> Result<()> {
    let fixture = Fixture::new()?;
    let installed = fixture.library.join("installed");
    fs::create_dir_all(installed.join("subdirectory"))?;
    let options = WorkOptions::default();
    let cancel = Cancellation::default();
    let protected = [installed.clone(), fixture.library.join(".wdeck-staging")];
    for library_root in [&installed, &installed.join("subdirectory")] {
        let plan = ImportPlan {
            library_root: library_root.clone(),
            ..fixture.plan(ImportMode::Copy)
        };
        let job = create(&fixture.db, &plan)?;
        assert_eq!(
            issue(&prepare_protected(&job, &options, &cancel, &protected).unwrap_err()),
            Issue::Conflict
        );
        assert!(!library_root.join(".wdeck-staging").exists());
    }
    let job = create(&fixture.db, &fixture.plan(ImportMode::Copy))?;
    prepare_protected(&job, &options, &cancel, &protected)?;
    assert!(fixture.room(&job).is_dir());
    Ok(())
}

#[test]
fn unsupported_filesystem_cannot_be_a_library() -> Result<()> {
    let fixture = Fixture::new()?;
    let plan = ImportPlan {
        library_root: "/proc".into(),
        ..fixture.plan(ImportMode::Copy)
    };
    assert_eq!(
        issue(&create(&fixture.db, &plan).unwrap_err()),
        Issue::Unsupported
    );
    assert!(list(&fixture.db)?.is_empty());
    Ok(())
}

#[test]
fn installed_entry_uses_verified_root_and_rejects_aliases() -> Result<()> {
    let fixture = Fixture::new()?;
    let origin = RootIdentity::capture(&fixture.source)?;
    let entry = fixture.source.join("起動.exe");
    let mut contents = String::new();
    open_installed_entry(&fixture.source, &origin, &entry)?.read_to_string(&mut contents)?;
    assert_eq!(contents, "synthetic entry");

    let outside = fixture.library.join("outside.exe");
    fs::write(&outside, b"outside")?;
    let symlink_entry = fixture.source.join("symlink.exe");
    symlink(&outside, &symlink_entry)?;
    let hardlink_entry = fixture.source.join("hardlink.exe");
    fs::hard_link(&outside, &hardlink_entry)?;
    let symlink_dir = fixture.source.join("other");
    symlink(&fixture.library, &symlink_dir)?;
    for alias in [
        outside,
        symlink_entry,
        hardlink_entry,
        symlink_dir.join("outside.exe"),
        fixture.source.join("../library/outside.exe"),
    ] {
        assert_eq!(
            issue(&open_installed_entry(&fixture.source, &origin, &alias).unwrap_err()),
            Issue::UnsafePath
        );
    }

    fs::rename(&fixture.source, fixture.root.join("previous"))?;
    fs::create_dir(&fixture.source)?;
    fs::write(&entry, b"synthetic replacement at original path")?;
    assert_eq!(
        issue(&open_installed_entry(&fixture.source, &origin, &entry).unwrap_err()),
        Issue::SourceChanged
    );
    Ok(())
}

use std::os::unix::fs::PermissionsExt;
