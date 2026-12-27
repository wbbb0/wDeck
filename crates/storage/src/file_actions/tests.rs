use super::*;
use std::fs;
use tempfile::TempDir;

struct Fixture {
    host: TempDir,
    first: Folder,
    second: Folder,
    cancel: Cancellation,
    options: WorkOptions,
}

impl Fixture {
    fn new() -> Result<Self> {
        let host = TempDir::new()?;
        let first = host.path().join("first");
        let second = host.path().join("second");
        fs::create_dir(&first)?;
        fs::create_dir(&second)?;
        Ok(Self {
            first: Folder::capture(&first, host.path())?,
            second: Folder::capture(&second, host.path())?,
            host,
            cancel: Cancellation::default(),
            options: WorkOptions::default(),
        })
    }

    fn execution(&self) -> Execution<'_> {
        Execution {
            home: self.host.path(),
            protected: &[],
            cancel: &self.cancel,
            options: &self.options,
            source_scope: None,
        }
    }
}

fn row(folder: &Folder, name: &str) -> Result<Row> {
    folder
        .rows([name.to_owned()])?
        .pop()
        .flatten()
        .ok_or_else(changed)
}

#[test]
fn file_and_folder_creation_copy_rename_move_and_undo() -> Result<()> {
    let fixture = Fixture::new()?;
    let run = fixture.execution();
    for (kind, name) in [(Kind::NewFolder, "文件夹"), (Kind::NewFile, "空文件.dat")] {
        let mut task = review(
            Request {
                kind,
                source: None,
                target: Some((&fixture.first, name)),
            },
            &[],
            &fixture.cancel,
        )?;
        task.execute(&run, |_| Ok(()))?;
        assert_eq!(task.phase, Phase::Done);
        assert!(fixture.first.path().join(name).exists());
        let mut undo = task.reverse()?;
        undo.execute(&run, |_| Ok(()))?;
        assert!(!fixture.first.path().join(name).exists());
    }
    let name = "资料 存档.sav";
    let file = fixture.first.path().join(name);
    fs::write(&file, b"file action payload")?;
    let original = fs::metadata(&file)?.modified()?;
    let source = row(&fixture.first, name)?;
    let mut copied = review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, name)),
        },
        &[],
        &fixture.cancel,
    )?;
    copied.execute(&run, |_| Ok(()))?;
    let duplicate = fixture.second.path().join(name);
    assert_eq!(fs::read(&duplicate)?, b"file action payload");
    assert_eq!(fs::metadata(&duplicate)?.modified()?, original);
    copied.reverse()?.execute(&run, |_| Ok(()))?;
    assert!(!duplicate.exists());
    assert!(file.exists());
    let mut renamed = review(
        Request {
            kind: Kind::Rename,
            source: Some(&source),
            target: Some((&fixture.first, "新名称.dat")),
        },
        &[],
        &fixture.cancel,
    )?;
    renamed.execute(&run, |_| Ok(()))?;
    let renamed_row = row(&fixture.first, "新名称.dat")?;
    let mut moved = review(
        Request {
            kind: Kind::Move,
            source: Some(&renamed_row),
            target: Some((&fixture.second, "new.dat")),
        },
        &[],
        &fixture.cancel,
    )?;
    moved.execute(&run, |_| Ok(()))?;
    assert!(!renamed_row.path().exists());
    moved.reverse()?.execute(&run, |_| Ok(()))?;
    assert_eq!(fs::read(renamed_row.path())?, b"file action payload");
    Ok(())
}

#[test]
fn trash_restore_checks_stale_targets_and_a_copied_file_changed_by_user_is_kept() -> Result<()> {
    let fixture = Fixture::new()?;
    let run = fixture.execution();
    let file = fixture.first.path().join("original");
    fs::write(&file, b"first")?;
    let source = row(&fixture.first, "original")?;
    let mut task = review(
        Request {
            kind: Kind::Trash,
            source: Some(&source),
            target: None,
        },
        &[],
        &fixture.cancel,
    )?;
    task.execute(&run, |_| Ok(()))?;
    assert!(!file.exists());
    fs::write(&file, b"new user's file")?;
    assert!(task.reverse()?.execute(&run, |_| Ok(())).is_err());
    assert_eq!(fs::read(&file)?, b"new user's file");
    fs::remove_file(&file)?;
    task.reverse()?.execute(&run, |_| Ok(()))?;
    assert_eq!(fs::read(&file)?, b"first");

    let mut copied = review(
        Request {
            kind: Kind::Copy,
            source: Some(&row(&fixture.first, "original")?),
            target: Some((&fixture.second, "copied")),
        },
        &[],
        &fixture.cancel,
    )?;
    copied.execute(&run, |_| Ok(()))?;
    let new_file = fixture.second.path().join("copied");
    fs::write(&new_file, b"new work")?;
    assert!(copied.reverse()?.execute(&run, |_| Ok(())).is_err());
    assert_eq!(fs::read(new_file)?, b"new work");
    Ok(())
}

#[test]
fn a_cached_listing_cannot_authorize_a_replaced_name() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let fixture = Fixture::new()?;
    let path = fixture.first.path().join("slot");
    fs::write(&path, b"listed")?;
    let inode = fs::symlink_metadata(&path)?.ino();
    let opened = fixture.first.open_live()?;
    let listed = ListedDirectory::from_dir(&opened)?;
    assert!(fixture
        .first
        .listed_rows(listed, [("slot".into(), inode)])?[0]
        .is_some());
    fs::rename(&path, fixture.first.path().join("prior"))?;
    fs::write(&path, b"replacement")?;
    assert!(fixture
        .first
        .listed_rows(listed, [("slot".into(), inode)])
        .is_err());
    let refreshed = ListedDirectory::from_dir(&opened)?;
    assert!(fixture
        .first
        .listed_rows(refreshed, [("slot".into(), inode)])?[0]
        .is_none());
    Ok(())
}

#[test]
fn stale_listing_protected_path_and_private_tree_are_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.first.path().join("slot");
    fs::write(&path, b"listed")?;
    let old = row(&fixture.first, "slot")?;
    fs::rename(&path, fixture.first.path().join("prior"))?;
    fs::write(&path, b"replacement")?;
    let rejected = review(
        Request {
            kind: Kind::Trash,
            source: Some(&old),
            target: None,
        },
        &[],
        &fixture.cancel,
    );
    assert!(matches!(rejected, Err(error) if crate::issue(&error) == Issue::SourceChanged));
    let replacement = row(&fixture.first, "slot")?;
    assert!(review(
        Request {
            kind: Kind::Trash,
            source: Some(&replacement),
            target: None
        },
        &[path],
        &fixture.cancel
    )
    .is_err());

    let hidden = fixture.first.path().join("regular");
    fs::create_dir(&hidden)?;
    fs::write(hidden.join(".wdeck-save-unrelated"), b"should stay private")?;
    let source = row(&fixture.first, "regular")?;
    assert!(review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, "outer"))
        },
        &[],
        &fixture.cancel
    )
    .is_err());
    let forbidden = review(
        Request {
            kind: Kind::NewFile,
            source: None,
            target: Some((&fixture.second, ".wdeck-staging")),
        },
        &[],
        &fixture.cancel,
    );
    assert!(matches!(forbidden, Err(error) if crate::issue(&error) == Issue::UnsafePath));
    Ok(())
}

#[test]
fn interrupted_staging_and_changed_prepared_content_keep_the_recovery_record() -> Result<()> {
    let fixture = Fixture::new()?;
    let file = fixture.first.path().join("original");
    fs::write(&file, b"original content")?;
    let source = row(&fixture.first, "original")?;
    let input = || Request {
        kind: Kind::Copy,
        source: Some(&source),
        target: Some((&fixture.second, "output")),
    };
    let mut before_copy = review(input(), &[], &fixture.cancel)?;
    let mut saved = None;
    assert!(before_copy
        .execute(&fixture.execution(), |state| {
            assert_eq!(state.phase, Phase::Approved);
            let stage = state.staging_path().ok_or_else(changed)?;
            assert!(!stage.join("payload").exists());
            saved = Some(serde_json::to_string(state)?);
            anyhow::bail!("simulated interruption before payload")
        })
        .is_err());
    let mut restarted: Intent = serde_json::from_str(saved.as_deref().ok_or_else(changed)?)?;
    let stage = restarted.staging_path().ok_or_else(changed)?.to_path_buf();
    fs::write(stage.join("payload"), b"incomplete")?;
    assert!(restarted.keep_visible(&fixture.cancel).is_err());
    assert_eq!(restarted.staging_path(), Some(stage.as_path()));
    assert_eq!(fs::read(stage.join("payload"))?, b"incomplete");
    assert!(!restarted.complete());

    let mut prepared = review(input(), &[], &fixture.cancel)?;
    assert!(prepared
        .execute(&fixture.execution(), |state| {
            if state.phase == Phase::Prepared {
                anyhow::bail!("simulated interruption after copy");
            }
            Ok(())
        })
        .is_err());
    let stage = prepared.staging_path().ok_or_else(changed)?.to_path_buf();
    fs::write(stage.join("keep.txt"), b"not owned by this task")?;
    assert!(prepared.keep_visible(&fixture.cancel).is_err());
    assert!(prepared.staged.is_some());
    assert!(stage.join("payload").exists());
    assert_eq!(fs::read(stage.join("keep.txt"))?, b"not owned by this task");
    fs::remove_file(stage.join("keep.txt"))?;
    fs::write(stage.join("payload"), b"changed staged file")?;
    assert!(prepared.keep_visible(&fixture.cancel).is_err());
    assert!(prepared.staged.is_some());
    assert_eq!(fs::read(stage.join("payload"))?, b"changed staged file");
    assert_eq!(fs::read(file)?, b"original content");
    Ok(())
}

#[test]
fn post_verification_changes_never_replace_recorded_payload_evidence() -> Result<()> {
    let fixture = Fixture::new()?;
    let root = fixture.first.path().join("payload");
    fs::create_dir(&root)?;
    fs::write(root.join("nested"), b"before")?;
    let source = row(&fixture.first, "payload")?;
    let reviewed = review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, "output")),
        },
        &[],
        &fixture.cancel,
    )?;
    let expected = reviewed.source.as_ref().ok_or_else(changed)?;

    let found = payload::verify(expected, false, &fixture.cancel)?;
    fs::write(root.join("nested"), b"edited")?;
    let bound = payload::bind_after_verify(expected, &found, false)?;
    assert_eq!(bound.evidence.digest(), expected.evidence.digest());
    assert!(guard_object(&bound, &fixture.cancel).is_err());

    fs::write(root.join("nested"), b"before")?;
    let (parent, file, at) = row(&fixture.first, "payload")?.open(&[], &fixture.cancel)?;
    let expected = Object {
        at,
        evidence: payload::evidence(file, &fixture.cancel)?.0,
    };
    let found = payload::verify(&expected, false, &fixture.cancel)?;
    drop(parent);
    fs::rename(&root, fixture.first.path().join("original"))?;
    fs::create_dir(&root)?;
    fs::write(root.join("nested"), b"before")?;
    assert!(payload::bind_after_verify(&expected, &found, true).is_err());
    Ok(())
}

#[test]
fn recovery_reclaims_the_staging_room_after_publication_only_when_proven_empty() -> Result<()> {
    let fixture = Fixture::new()?;
    for (name, already_cleaned) in [("unknown", false), ("cleaned", true)] {
        let mut task = review(
            Request {
                kind: Kind::NewFile,
                source: None,
                target: Some((&fixture.second, name)),
            },
            &[],
            &fixture.cancel,
        )?;
        assert!(task
            .execute(&fixture.execution(), |current| {
                if current.phase == Phase::Prepared {
                    anyhow::bail!("simulated interruption");
                }
                Ok(())
            })
            .is_err());
        let stage = task.staging_path().ok_or_else(changed)?.to_path_buf();
        let ready = task.staged.as_ref().ok_or_else(changed)?;
        let source = ready.object.at.open()?;
        let target = task.destination.as_ref().ok_or_else(changed)?;
        let destination = target.open()?;
        source.rename_noreplace(ready.object.at.leaf()?, &destination, target.leaf()?)?;
        destination.sync()?;
        if already_cleaned {
            task.stage_room
                .as_ref()
                .ok_or_else(changed)?
                .discard_empty(&fixture.cancel)?;
        } else {
            fs::write(stage.join("unexpected"), b"preserve on recovery")?;
        }

        let mut reopened: Intent = serde_json::from_str(&serde_json::to_string(&task)?)?;
        if !already_cleaned {
            assert!(reopened.inspect(&fixture.cancel).is_err());
            assert_eq!(reopened.phase, Phase::Prepared);
            assert_eq!(reopened.staging_path(), Some(stage.as_path()));
            assert_eq!(fs::read(stage.join("unexpected"))?, b"preserve on recovery");
            fs::remove_file(stage.join("unexpected"))?;
        }
        reopened.inspect(&fixture.cancel)?;
        assert_eq!(reopened.phase, Phase::Done);
        assert!(reopened.staging_path().is_none());
        assert!(!fixture.second.path().join(path::STAGING).exists());
        assert!(fixture.second.path().join(name).is_file());
    }
    Ok(())
}

#[test]
fn interrupted_case_change_waits_for_the_old_volume_and_restores_the_original_name() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.first.path().join("Game");
    fs::write(&old, b"original")?;
    let source = row(&fixture.first, "Game")?;
    let mut renamed = review(
        Request {
            kind: Kind::Rename,
            source: Some(&source),
            target: Some((&fixture.first, "game")),
        },
        &[],
        &fixture.cancel,
    )?;
    let intermediate = renamed
        .case_intermediate
        .as_ref()
        .ok_or_else(changed)?
        .path
        .clone();
    fs::rename(&old, &intermediate)?;
    let offline = fixture.host.path().join("volume-offline");
    fs::rename(fixture.first.path(), &offline)?;
    assert!(renamed.keep_visible(&fixture.cancel).is_err());
    assert!(!renamed.complete());
    fs::rename(offline, fixture.first.path())?;
    renamed.keep_visible(&fixture.cancel)?;
    assert_eq!(fs::read(old)?, b"original");
    assert!(!intermediate.exists());
    assert_eq!(renamed.phase, Phase::KeptBoth);
    Ok(())
}

#[test]
fn successful_output_does_not_poison_the_parent_for_later_operations() -> Result<()> {
    let fixture = Fixture::new()?;
    let parent = fixture.first.path();
    let sub = parent.join("folder");
    fs::create_dir(&sub)?;
    let target = Folder::capture(&sub, fixture.host.path())?;
    let mut create = review(
        Request {
            kind: Kind::NewFile,
            source: None,
            target: Some((&target, "note")),
        },
        &[],
        &fixture.cancel,
    )?;
    create.execute(&fixture.execution(), |_| Ok(()))?;
    assert!(!sub.join(path::STAGING).exists());
    let source = row(&fixture.first, "folder")?;
    let mut renamed = review(
        Request {
            kind: Kind::Rename,
            source: Some(&source),
            target: Some((&fixture.first, "renamed")),
        },
        &[],
        &fixture.cancel,
    )?;
    renamed.execute(&fixture.execution(), |_| Ok(()))?;
    let source = row(&fixture.first, "renamed")?;
    let mut copied = review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, "copied")),
        },
        &[],
        &fixture.cancel,
    )?;
    copied.execute(&fixture.execution(), |_| Ok(()))?;
    assert!(!fixture.second.path().join(path::STAGING).exists());
    let source = row(&fixture.second, "copied")?;
    let mut recycled = review(
        Request {
            kind: Kind::Trash,
            source: Some(&source),
            target: None,
        },
        &[],
        &fixture.cancel,
    )?;
    recycled.execute(&fixture.execution(), |_| Ok(()))?;
    assert!(!source.path().exists());

    let private =
        Dir::open(fixture.second.path())?.mkdir(std::ffi::OsStr::new(path::STAGING), 0o700)?;
    private.create_file(std::ffi::OsStr::new("unrelated"), 0o600)?;
    let mut create = review(
        Request {
            kind: Kind::NewFile,
            source: None,
            target: Some((&fixture.second, "other")),
        },
        &[],
        &fixture.cancel,
    )?;
    create.execute(&fixture.execution(), |_| Ok(()))?;
    assert!(private.has_name(std::ffi::OsStr::new("unrelated"))?);
    Ok(())
}

#[test]
#[ignore = "requires a second supported local filesystem"]
fn cross_device_copy_checkpoint_retains_source_until_new_approval() -> Result<()> {
    let fixture = Fixture::new()?;
    let volume = std::env::var_os("WDECK_FILE_ACTIONS_TEST_VOLUME").ok_or_else(changed)?;
    let target = TempDir::new_in(volume)?;
    let destination = Folder::capture(target.path(), fixture.host.path())?;
    let file = fixture.first.path().join("record");
    fs::write(&file, b"copied across devices")?;
    let source = row(&fixture.first, "record")?;
    let mut task = review(
        Request {
            kind: Kind::Move,
            source: Some(&source),
            target: Some((&destination, "copy")),
        },
        &[],
        &fixture.cancel,
    )?;
    assert!(task.cross_volume());
    let record = |phase: Phase| {
        move |state: &Intent| {
            if state.phase == phase {
                anyhow::bail!("simulated interruption");
            }
            Ok(())
        }
    };
    assert!(task
        .execute(&fixture.execution(), record(Phase::Published))
        .is_err());
    let persisted = serde_json::to_string(&task)?;
    let mut restarted: Intent = serde_json::from_str(&persisted)?;
    restarted.inspect(&fixture.cancel)?;
    assert_eq!(restarted.phase, Phase::Published);
    assert_eq!(fs::read(&file)?, b"copied across devices");
    assert_eq!(
        fs::read(target.path().join("copy"))?,
        b"copied across devices"
    );
    restarted.finish_cross_volume(&fixture.execution(), |_| Ok(()))?;
    assert!(!file.exists());
    assert!(restarted.admits_undo());
    assert_eq!(
        fs::read(target.path().join("copy"))?,
        b"copied across devices"
    );
    Ok(())
}
