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
fn preserve_incomplete_stage_and_unrecorded_allocation_without_touching_any_payload() -> Result<()>
{
    let fixture = Fixture::new()?;
    let original = fixture.first.path().join("original");
    fs::write(&original, b"original")?;
    let source = row(&fixture.first, "original")?;
    let mut allocation = review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, "target")),
        },
        &[],
        &fixture.cancel,
    )?;
    let mut before_allocation = allocation.clone();
    assert!(allocation
        .execute(&fixture.execution(), |_| anyhow::bail!(
            "before stage checkpoint"
        ))
        .is_err());
    let stage = allocation.staging_path().ok_or_else(changed)?.to_owned();
    let stage_root = stage.parent().ok_or_else(changed)?;
    let payload = stage.join("payload");
    fs::write(&payload, b"incomplete")?;
    let outside = fixture.second.path().join("target");
    fs::write(&outside, b"existing destination")?;

    let before = fs::read(&payload)?;
    allocation.preserve_interrupted_copy(&fixture.cancel)?;
    assert_eq!(allocation.phase, Phase::KeptBoth);
    assert_eq!(allocation.preserved_stage_path(), Some(stage.clone()));
    let evidence = allocation.preservation().ok_or_else(changed)?;
    assert_eq!(evidence.stage, Some(PreservedPath::Verified));
    assert_eq!(evidence.source, Some(PreservedPath::Verified));
    assert_eq!(evidence.destination, PreservedPath::Present);

    before_allocation.preserve_interrupted_copy(&fixture.cancel)?;
    let evidence = before_allocation.preservation().ok_or_else(changed)?;
    assert_eq!(evidence.stage, Some(PreservedPath::Present));
    let mut reopened: Intent = serde_json::from_str(&serde_json::to_string(&before_allocation)?)?;
    assert!(reopened.complete() && !reopened.admits_undo());
    assert!(reopened.preserve_interrupted_copy(&fixture.cancel).is_err());
    assert_eq!(fs::read(&payload)?, before);
    assert_eq!(fs::read(&original)?, b"original");
    assert_eq!(fs::read(&outside)?, b"existing destination");

    let parent = fixture.host.path().join("volume-away");
    fs::rename(fixture.second.path(), &parent)?;
    fs::create_dir(fixture.second.path())?;
    reopened.recheck_preserved_stage(&fixture.cancel)?;
    assert_eq!(
        reopened.preservation().ok_or_else(changed)?.stage,
        Some(PreservedPath::Unavailable)
    );
    fs::remove_dir(fixture.second.path())?;
    fs::rename(&parent, fixture.second.path())?;
    let replaced = fixture.second.path().join("different-root");
    fs::rename(stage_root, &replaced)?;
    fixture
        .second
        .open_live()?
        .mkdir(std::ffi::OsStr::new(path::STAGING), 0o700)?;
    reopened.recheck_preserved_stage(&fixture.cancel)?;
    assert!(reopened.preserved_stage_path().is_some());
    fs::remove_dir(stage_root)?;
    fs::rename(replaced, stage_root)?;
    fs::remove_file(&payload)?;
    fs::remove_file(stage.join("owner"))?;
    fs::remove_dir(&stage)?;
    reopened.recheck_preserved_stage(&fixture.cancel)?;
    assert!(reopened.preserved_stage_path().is_none());
    Ok(())
}

#[test]
fn cleanup_of_prepared_stage_requires_the_verified_original_and_fresh_confirmation() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = fixture.first.path().join("original");
    fs::write(&original, b"original")?;
    let source = row(&fixture.first, "original")?;
    let mut intent = review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, "target")),
        },
        &[],
        &fixture.cancel,
    )?;
    assert!(intent
        .execute(&fixture.execution(), |state| {
            if state.phase == Phase::Prepared {
                anyhow::bail!("stop before publish")
            }
            Ok(())
        })
        .is_err());
    let stage = intent.staging_path().ok_or_else(changed)?.to_owned();
    fs::write(&original, b"changed")?;
    assert!(intent.discard_private_stage(&fixture.cancel).is_err());
    assert!(stage.join("payload").is_file());

    let source = row(&fixture.first, "original")?;
    let mut fresh = review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, "target")),
        },
        &[],
        &fixture.cancel,
    )?;
    assert!(fresh
        .execute(&fixture.execution(), |state| {
            if state.phase == Phase::Prepared {
                anyhow::bail!("stop before publish")
            }
            Ok(())
        })
        .is_err());
    let approved = fresh.staging_path().ok_or_else(changed)?.to_owned();
    assert!(fresh
        .discard_interrupted_copy(&fixture.execution(), |_| anyhow::bail!("lease revoked"))
        .is_err());
    assert!(approved.join("payload").is_file());
    fresh.discard_interrupted_copy(&fixture.execution(), |_| Ok(()))?;
    assert!(!approved.exists());
    assert!(stage.join("payload").is_file());
    assert_eq!(fs::read(original)?, b"changed");
    Ok(())
}

#[test]
fn cleanup_rechecks_the_recorded_stage_after_the_actor_acknowledges() -> Result<()> {
    let fixture = Fixture::new()?;
    for directory in [false, true] {
        let original = fixture
            .first
            .path()
            .join(if directory { "directory" } else { "file" });
        if directory {
            fs::create_dir(&original)?;
            fs::write(original.join("child"), b"directory content")?;
        } else {
            fs::write(&original, b"file content")?;
        }
        let source = row(
            &fixture.first,
            original
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(changed)?,
        )?;
        let mut intent = review(
            Request {
                kind: Kind::Copy,
                source: Some(&source),
                target: Some((&fixture.second, "target")),
            },
            &[],
            &fixture.cancel,
        )?;
        assert!(intent
            .execute(&fixture.execution(), |state| {
                if state.phase == Phase::Prepared {
                    anyhow::bail!("stop before publish")
                }
                Ok(())
            })
            .is_err());
        let payload = intent.staging_path().ok_or_else(changed)?.join("payload");
        let outside = fixture.second.path().join(if directory {
            "outside-directory"
        } else {
            "outside-file"
        });
        assert!(intent
            .discard_interrupted_copy(&fixture.execution(), |_| {
                fs::rename(&payload, &outside)?;
                if !directory {
                    fs::write(&payload, b"replacement")?;
                }
                Ok(())
            })
            .is_err());
        assert_eq!(intent.phase, Phase::Prepared);
        if directory {
            assert_eq!(fs::read(outside.join("child"))?, b"directory content");
            assert_eq!(fs::read(original.join("child"))?, b"directory content");
        } else {
            assert_eq!(fs::read(&outside)?, b"file content");
            assert_eq!(fs::read(&payload)?, b"replacement");
            assert_eq!(fs::read(&original)?, b"file content");
        }
    }
    Ok(())
}

#[test]
fn preserving_a_published_but_unrecorded_copy_keeps_old_and_new_objects() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = fixture.first.path().join("original");
    let target = fixture.second.path().join("target");
    fs::write(&original, b"complete copy")?;
    let source = row(&fixture.first, "original")?;
    let mut planned = review(
        Request {
            kind: Kind::Copy,
            source: Some(&source),
            target: Some((&fixture.second, "target")),
        },
        &[],
        &fixture.cancel,
    )?;
    assert!(planned
        .execute(&fixture.execution(), |state| {
            if state.phase == Phase::Prepared {
                anyhow::bail!("stop before publish")
            }
            Ok(())
        })
        .is_err());
    let approved = serde_json::to_string(&planned)?;
    let staged = planned.staged.as_ref().ok_or_else(changed)?;
    planned.result = Some(staged.publish(
        planned.destination.as_ref().ok_or_else(changed)?,
        &fixture.cancel,
    )?);
    let mut reopened: Intent = serde_json::from_str(&approved)?;
    fs::write(&original, b"changed externally")?;
    assert!(reopened
        .discard_interrupted_copy(&fixture.execution(), |_| Ok(()))
        .is_err());
    reopened.preserve_interrupted_copy(&fixture.cancel)?;
    let evidence = reopened.preservation().ok_or_else(changed)?;
    assert_eq!(evidence.source, Some(PreservedPath::Present));
    assert_eq!(evidence.destination, PreservedPath::Verified);
    assert_eq!(fs::read(&original)?, b"changed externally");
    assert_eq!(fs::read(&target)?, b"complete copy");
    assert!(reopened
        .preserved_stage_path()
        .ok_or_else(changed)?
        .join("owner")
        .is_file());
    planned.preserve_interrupted_copy(&fixture.cancel)?;
    assert_eq!(
        planned.preservation().ok_or_else(changed)?.destination,
        PreservedPath::Verified
    );
    Ok(())
}

#[test]
fn retaining_after_a_recycle_checkpoint_requires_evidence_the_ticket_was_unused() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = fixture.first.path().join("original");
    fs::write(&original, b"original")?;
    let source = row(&fixture.first, "original")?;
    let mut intent = review(
        Request {
            kind: Kind::Trash,
            source: Some(&source),
            target: None,
        },
        &[],
        &fixture.cancel,
    )?;
    assert!(intent
        .execute(&fixture.execution(), |_| anyhow::bail!(
            "before recycle rename"
        ))
        .is_err());
    assert!(intent.recycle_receipt_path().is_some());
    assert!(!intent.can_preserve_interrupted_copy());
    let copy = fixture.first.path().join("different");
    fs::rename(&original, &copy)?;
    fs::write(&original, b"new")?;
    assert!(intent.keep_visible(&fixture.cancel).is_err());
    assert!(!intent.complete());
    fs::remove_file(&original)?;
    fs::rename(copy, &original)?;
    // Re-review uses the original confirmation when it still has the same
    // metadata; moving the file out of place can change that evidence.
    assert_eq!(fs::read(&original)?, b"original");
    let mut safe = review(
        Request {
            kind: Kind::Trash,
            source: Some(&row(&fixture.first, "original")?),
            target: None,
        },
        &[],
        &fixture.cancel,
    )?;
    assert!(safe
        .execute(&fixture.execution(), |_| anyhow::bail!(
            "before recycle rename"
        ))
        .is_err());
    safe.keep_visible(&fixture.cancel)?;
    assert!(safe.complete() && original.exists());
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
    renamed.inspect(&fixture.cancel)?;
    assert_eq!(renamed.phase, Phase::Approved);
    fs::rename(&old, &intermediate)?;
    let offline = fixture.host.path().join("volume-offline");
    fs::rename(fixture.first.path(), &offline)?;
    assert!(renamed.keep_visible(&fixture.cancel).is_err());
    assert!(!renamed.complete());
    fs::rename(offline, fixture.first.path())?;
    assert!(renamed.keep_visible(&fixture.cancel).is_err());
    assert!(renamed
        .recover_case_rename(
            &Execution {
                protected: std::slice::from_ref(&old),
                ..fixture.execution()
            },
            |_| Ok(()),
        )
        .is_err());
    fs::write(&old, b"other")?;
    assert!(renamed
        .recover_case_rename(&fixture.execution(), |_| Ok(()))
        .is_err());
    assert_eq!(fs::read(&old)?, b"other");
    assert_eq!(fs::read(&intermediate)?, b"original");
    fs::remove_file(&old)?;
    renamed.recover_case_rename(&fixture.execution(), |_| Ok(()))?;
    assert_eq!(fs::read(old)?, b"original");
    assert!(!intermediate.exists());
    assert_eq!(renamed.phase, Phase::KeptBoth);
    Ok(())
}

#[test]
fn published_case_rename_with_later_edits_can_be_closed_without_moving_anything() -> Result<()> {
    let fixture = Fixture::new()?;
    let source_path = fixture.first.path().join("Game");
    let target_path = fixture.first.path().join("game");
    fs::write(&source_path, b"original")?;
    let source = row(&fixture.first, "Game")?;
    let mut rename = review(
        Request {
            kind: Kind::Rename,
            source: Some(&source),
            target: Some((&fixture.first, "game")),
        },
        &[],
        &fixture.cancel,
    )?;
    let mut initial = rename.clone();
    assert!(rename
        .execute(&fixture.execution(), |state| {
            if state.phase == Phase::Published {
                anyhow::bail!("stop before final commit")
            }
            Ok(())
        })
        .is_err());
    assert_eq!(rename.phase, Phase::Published);
    fs::write(&target_path, b"edited after rename")?;
    rename.inspect(&fixture.cancel)?;
    assert_eq!(rename.phase, Phase::Published);
    rename.keep_visible(&fixture.cancel)?;
    initial.keep_visible(&fixture.cancel)?;
    assert_eq!(initial.phase, Phase::KeptBoth);
    assert_eq!(rename.phase, Phase::KeptBoth);
    assert!(!rename.admits_undo());
    assert!(!source_path.exists());
    assert_eq!(fs::read(target_path)?, b"edited after rename");
    Ok(())
}

#[test]
#[ignore = "requires WDECK_FILE_ACTIONS_CASEFOLD_DIR on an isolated local filesystem"]
fn casefold_alias_is_not_a_published_case_rename() -> Result<()> {
    let Some(root) = std::env::var_os("WDECK_FILE_ACTIONS_CASEFOLD_DIR") else {
        return Ok(());
    };
    let temporary = tempfile::tempdir_in(root)?;
    let folder = Folder::capture(temporary.path(), temporary.path())?;
    let cancel = Cancellation::default();
    let original = temporary.path().join("Name");
    fs::write(&original, b"casefold content")?;
    assert_eq!(
        fs::read(temporary.path().join("name"))?,
        b"casefold content"
    );
    let row = row(&folder, "Name")?;
    let mut intent = review(
        Request {
            kind: Kind::Rename,
            source: Some(&row),
            target: Some((&folder, "name")),
        },
        &[],
        &cancel,
    )?;
    intent.inspect(&cancel)?;
    assert_eq!(intent.phase, Phase::Approved);
    let interim = intent
        .case_intermediate_path()
        .ok_or_else(changed)?
        .to_owned();
    fs::rename(&original, &interim)?;
    fs::rename(&interim, temporary.path().join("name"))?;
    intent.inspect(&cancel)?;
    assert_eq!(intent.phase, Phase::Done);
    assert!(std::fs::read_dir(temporary.path())?
        .any(|item| item.is_ok_and(|item| item.file_name() == "name")));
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

#[test]
#[ignore = "requires a second supported local filesystem"]
fn direct_retirement_retry_does_not_replace_a_partially_committed_trash_ticket() -> Result<()> {
    let fixture = Fixture::new()?;
    let volume = std::env::var_os("WDECK_FILE_ACTIONS_TEST_VOLUME").ok_or_else(changed)?;
    let target = TempDir::new_in(volume)?;
    let destination = Folder::capture(target.path(), fixture.host.path())?;
    let original = fixture.first.path().join("record");
    fs::write(&original, b"verified old copy")?;
    let source = row(&fixture.first, "record")?;
    let mut intent = review(
        Request {
            kind: Kind::Move,
            source: Some(&source),
            target: Some((&destination, "copy")),
        },
        &[],
        &fixture.cancel,
    )?;
    assert!(intent.cross_volume());
    assert!(intent
        .execute(&fixture.execution(), |state| {
            if state.phase == Phase::Published {
                anyhow::bail!("pause when copy is published")
            }
            Ok(())
        })
        .is_err());
    let prepared = recycle::prepare(
        fixture.host.path(),
        intent.source.as_ref().ok_or_else(changed)?,
        &[],
        &fixture.cancel,
    )?;
    let ticket = prepared.record.clone();
    let receipt = ticket.info_path().to_owned();
    let retired = ticket.object.at.path.clone();
    intent.retirement = Some(ticket.clone());
    let journal = serde_json::to_string(&intent)?;

    // Crash after linking the trash info but before moving the old source.
    prepared.publish_info()?;
    let mut retry: Intent = serde_json::from_str(&journal)?;
    assert!(retry
        .finish_cross_volume(&fixture.execution(), |_| Ok(()))
        .is_err());
    assert_eq!(retry.retirement, Some(ticket.clone()));
    assert_eq!(retry.phase, Phase::Published);
    assert!(receipt.is_file() && !retired.exists());
    assert_eq!(fs::read(&original)?, b"verified old copy");

    // Crash after the rename but before updating the session journal. A
    // later file at the old name belongs to the user, not to this operation.
    fs::rename(&original, &retired)?;
    fs::write(&original, b"new file at original name")?;
    retry.finish_cross_volume(&fixture.execution(), |_| Ok(()))?;
    assert_eq!(retry.retirement, Some(ticket));
    assert_eq!(retry.phase, Phase::Done);
    assert_eq!(fs::read(&retired)?, b"verified old copy");
    assert_eq!(fs::read(&original)?, b"new file at original name");
    assert_eq!(fs::read(target.path().join("copy"))?, b"verified old copy");
    Ok(())
}
