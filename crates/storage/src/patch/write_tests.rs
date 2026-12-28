use super::*;
use crate::{issue, WorkPhase};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    sync::Arc,
};

fn fixture() -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("src");
    let game = temp.path().join("game");
    fs::create_dir(&src)?;
    fs::create_dir(&game)?;
    Ok((temp, src, game))
}

fn select(src: &Path, cancel: &Cancellation) -> Result<(Folder, Vec<MemberId>)> {
    let f = Folder::scan(src, &RootIdentity::capture(src)?, Limits::default(), cancel)?;
    let ids = f.index().children(None)?.iter().map(|m| m.id).collect();
    Ok((f, ids))
}

fn prepare(src: &Path, game: &Path) -> Result<Prepared> {
    let cancel = Cancellation::default();
    let (f, ids) = select(src, &cancel)?;
    let target = Target {
        game,
        origin: &RootIdentity::capture(game)?,
        subdirectory: None,
    };
    let preview = f.preview(None, &ids, target, &cancel)?;
    f.prepare(None, &ids, target, &preview, &cancel, || Ok(()))
}

fn publish(p: Prepared) -> PublishReport {
    p.publish(&Cancellation::default(), |_, _| Ok(()))
}

#[test]
fn only_selected_layer_is_published_with_safe_modes_and_durable_receipt() -> Result<()> {
    fn send<T: Send>() {}
    send::<Prepared>();
    let (_temp, src, game) = fixture()?;
    fs::create_dir_all(src.join("package/data/empty"))?;
    fs::write(src.join("package/data/bin"), b"new binary")?;
    fs::write(src.join("package/.hidden"), b"new file")?;
    fs::set_permissions(
        src.join("package/.hidden"),
        fs::Permissions::from_mode(0o775),
    )?;
    fs::write(src.join("package/skip"), b"skip")?;
    fs::create_dir_all(game.join("T/data"))?;
    fs::write(game.join("T/data/keep"), b"unrelated")?;
    fs::write(game.join("T/data/bin"), b"old binary")?;
    fs::set_permissions(game.join("T/data/bin"), fs::Permissions::from_mode(0o751))?;
    let cancel = Cancellation::default();
    let (f, parents) = select(&src, &cancel)?;
    let parent = Some(parents[0]);
    let ids: Vec<_> = f
        .index()
        .children(parent)?
        .iter()
        .filter(|m| !m.path.ends_with("skip"))
        .map(|m| m.id)
        .collect();
    let target = Target {
        game: &game,
        origin: &RootIdentity::capture(&game)?,
        subdirectory: Some((Path::new("T"), &RootIdentity::capture(&game.join("T"))?)),
    };
    let preview = f.preview(parent, &ids, target, &cancel)?;
    let p = f.prepare(parent, &ids, target, &preview, &cancel, || Ok(()))?;
    let stage: StageIdentity = serde_json::from_slice(&serde_json::to_vec(p.stage())?)?;
    assert_eq!(&stage, p.stage());
    stage.origin.open_verified(&stage.path)?.check_private()?;
    assert_eq!(fs::read(game.join("T/data/bin"))?, b"old binary");
    assert!(!game.join("T/data/empty").exists());
    let mut paths = Vec::new();
    let report = p.publish(&cancel, |path, done| {
        assert_eq!(paths.len(), done.directories + done.added + done.replaced);
        paths.push(path.to_owned());
        Ok(())
    });
    report.result?;
    assert!(!report.review);
    assert_eq!(
        report.done,
        Counts {
            directories: 1,
            added: 1,
            replaced: 1
        }
    );
    assert_eq!(
        paths,
        ["T/data/empty", "T/data/bin", "T/.hidden"].map(PathBuf::from)
    );
    assert!(!stage.path.exists());
    assert!(game.join("T/data/empty").is_dir());
    assert_eq!(fs::read(game.join("T/data/bin"))?, b"new binary");
    assert_eq!(
        fs::metadata(game.join("T/data/bin"))?.mode() & 0o7777,
        0o751
    );
    assert_eq!(fs::metadata(game.join("T/.hidden"))?.mode() & 0o7777, 0o644);
    assert_eq!(fs::read(game.join("T/data/keep"))?, b"unrelated");
    assert!(!game.join("T/skip").exists());
    assert_eq!(fs::read(src.join("package/data/bin"))?, b"new binary");
    Ok(())
}

#[test]
fn stale_plan_denied_check_and_cancelled_copy_never_create_game_entries() -> Result<()> {
    let (temp, src, game) = fixture()?;
    fs::write(src.join("one"), vec![7; 1024 * 1024])?;
    let cancel = Cancellation::default();
    let (f, ids) = select(&src, &cancel)?;
    let target = Target {
        game: &game,
        origin: &RootIdentity::capture(&game)?,
        subdirectory: None,
    };
    let mut preview = f.preview(None, &ids, target, &cancel)?;
    let error = f
        .prepare(None, &ids, target, &preview, &cancel, || {
            Err(problem(Issue::Busy, "busy"))
        })
        .err()
        .unwrap();
    assert_eq!(issue(&error), Issue::Busy);
    let token = cancel.clone();
    let worker = cancel.clone().with_progress(Some(Arc::new(move |p| {
        if p.phase == WorkPhase::Copy {
            token.cancel();
        }
    })));
    let error = f
        .prepare(None, &ids, target, &preview, &worker, || Ok(()))
        .err()
        .unwrap();
    assert_eq!(issue(&error), Issue::Cancelled);
    preview.changes[0].destination = "elsewhere".into();
    let error = f
        .prepare(
            None,
            &ids,
            target,
            &preview,
            &Cancellation::default(),
            || Ok(()),
        )
        .err()
        .unwrap();
    assert_eq!(issue(&error), Issue::SourceChanged);
    assert_eq!(temp.path().read_dir()?.count(), 2);
    assert!(game.read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn source_or_target_change_before_first_write_invalidates_entire_plan() -> Result<()> {
    for source in [true, false] {
        let (_temp, src, game) = fixture()?;
        fs::write(src.join("a"), b"first")?;
        fs::write(src.join("b"), b"second")?;
        fs::write(game.join("b"), b"older")?;
        let p = prepare(&src, &game)?;
        let stage = p.stage().path.clone();
        fs::write(
            if source {
                src.join("b")
            } else {
                game.join("b")
            },
            b"other version",
        )?;
        let report = publish(p);
        assert!(report.result.is_err() && !report.review);
        assert_eq!(report.done, Counts::default());
        assert!(!stage.exists() && !game.join("a").exists());
    }
    Ok(())
}

#[test]
fn cancellation_and_permission_loss_stop_at_next_boundary() -> Result<()> {
    for cancel in [true, false] {
        let (_temp, src, game) = fixture()?;
        fs::create_dir(src.join("new"))?;
        fs::write(src.join("new/a"), b"first")?;
        fs::write(src.join("new/b"), b"second")?;
        let p = prepare(&src, &game)?;
        let token = Cancellation::default();
        let report = p.publish(&token, |path, _| {
            if path.ends_with("b") {
                if cancel {
                    token.cancel();
                } else {
                    return Err(problem(Issue::Busy, "busy"));
                }
            }
            Ok(())
        });
        assert_eq!(
            issue(&report.result.unwrap_err()),
            if cancel {
                Issue::Cancelled
            } else {
                Issue::Busy
            }
        );
        assert_eq!(
            report.done,
            Counts {
                directories: 1,
                added: 1,
                replaced: 0
            }
        );
        assert!(!report.review);
        assert_eq!(fs::read(game.join("new/a"))?, b"first");
        assert!(!game.join("new/b").exists());
    }
    Ok(())
}

#[test]
fn changed_ancestor_equivalent_name_or_source_after_callback_blocks_publication() -> Result<()> {
    for case in 0..4 {
        let (temp, src, game) = fixture()?;
        let other = temp.path().join("other");
        fs::create_dir(&other)?;
        fs::create_dir(src.join("data"))?;
        fs::create_dir(game.join("data"))?;
        fs::write(src.join("data/file"), b"new")?;
        let p = prepare(&src, &game)?;
        let report = p.publish(&Cancellation::default(), |_, _| {
            match case {
                0 => {
                    fs::rename(game.join("data"), temp.path().join("was"))?;
                    symlink(&other, game.join("data"))?;
                }
                1 => fs::write(game.join("data/FILE"), b"competing")?,
                2 => fs::write(src.join("data/file"), b"rewritten")?,
                _ => {
                    fs::rename(&game, temp.path().join("was"))?;
                    fs::create_dir_all(game.join("data"))?;
                }
            }
            Ok(())
        });
        assert!(report.result.is_err());
        assert_eq!(report.done, Counts::default());
        assert!(!game.join("data/file").exists());
        assert!(other.read_dir()?.next().is_none());
    }
    Ok(())
}

#[test]
fn stage_discard_requires_identity_and_never_removes_unexpected_entries() -> Result<()> {
    for case in 0..4 {
        let (temp, src, game) = fixture()?;
        fs::write(src.join("a"), b"first")?;
        let p = prepare(&src, &game)?;
        let path = p.stage().path.clone();
        match case {
            0 => {
                p.discard()?;
                assert!(!path.exists());
            }
            1 => {
                fs::write(path.join("foreign"), b"outside")?;
                assert!(p.discard().is_err());
                assert_eq!(fs::read(path.join("foreign"))?, b"outside");
            }
            2 => {
                fs::rename(&path, temp.path().join("moved"))?;
                fs::create_dir(&path)?;
                fs::write(path.join("0"), b"outside")?;
                let report = publish(p);
                assert!(report.review && report.result.is_err());
                assert_eq!(fs::read(path.join("0"))?, b"outside");
            }
            _ => {
                fs::write(path.join("0"), b"corrupted")?;
                let report = publish(p);
                assert!(report.review && report.result.is_err());
                assert_eq!(fs::read(path.join("0"))?, b"corrupted");
            }
        }
        assert!(game.read_dir()?.next().is_none());
    }
    Ok(())
}

#[test]
fn unsafe_modes_and_insufficient_reserve_fail_before_publication() -> Result<()> {
    let (temp, src, game) = fixture()?;
    fs::write(src.join("data"), b"new")?;
    fs::write(game.join("data"), b"old")?;
    fs::set_permissions(game.join("data"), fs::Permissions::from_mode(0o4755))?;
    assert_eq!(
        issue(&prepare(&src, &game).err().unwrap()),
        Issue::UnsafePath
    );
    fs::set_permissions(game.join("data"), fs::Permissions::from_mode(0o644))?;
    fs::set_permissions(&game, fs::Permissions::from_mode(0o777))?;
    assert!(prepare(&src, &game).is_err());
    fs::set_permissions(&game, fs::Permissions::from_mode(0o755))?;
    let cancel = Cancellation::default();
    let limits = Limits {
        keep_free_bytes: u64::MAX / 2,
        ..Default::default()
    };
    let f = Folder::scan(&src, &RootIdentity::capture(&src)?, limits, &cancel)?;
    let ids = [f.index().children(None)?[0].id];
    let target = Target {
        game: &game,
        origin: &RootIdentity::capture(&game)?,
        subdirectory: None,
    };
    let preview = f.preview(None, &ids, target, &cancel)?;
    let error = f
        .prepare(None, &ids, target, &preview, &cancel, || Ok(()))
        .err()
        .unwrap();
    assert_eq!(issue(&error), Issue::NoSpace);
    assert_eq!(fs::read(game.join("data"))?, b"old");
    assert_eq!(temp.path().read_dir()?.count(), 2);
    Ok(())
}

#[test]
fn changed_displaced_file_with_same_size_and_mtime_is_restored() -> Result<()> {
    let (_temp, src, game) = fixture()?;
    fs::write(src.join("a"), b"new")?;
    fs::write(game.join("a"), b"old")?;
    let p = prepare(&src, &game)?;
    let a = game.join("a");
    publish::race::inject(false, move || {
        let time = fs::metadata(&a).unwrap().modified().unwrap();
        fs::write(&a, b"xxx").unwrap();
        fs::File::open(a).unwrap().set_modified(time).unwrap();
    });
    let report = publish(p);
    assert!(report.result.is_err() && !report.review);
    assert_eq!(report.done, Counts::default());
    assert_eq!(fs::read(game.join("a"))?, b"xxx");
    Ok(())
}

#[test]
#[ignore = "requires a private mount namespace and mount --bind"]
fn bind_at_last_admission_cannot_redirect_a_write() -> Result<()> {
    const FIXTURE: &str = "WD_PATCH_WRITE_MOUNT";
    let Some(base) = std::env::var_os(FIXTURE) else {
        let temp = tempfile::tempdir()?;
        let status = std::process::Command::new("unshare")
            .args(["--mount", "--propagation", "private"])
            .arg(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "patch::write_tests::bind_at_last_admission_cannot_redirect_a_write",
            ])
            .env(FIXTURE, temp.path())
            .status()?;
        assert!(status.success());
        return Ok(());
    };
    let base = PathBuf::from(base);
    let src = base.join("src");
    let game = base.join("game");
    let outside = base.join("outside");
    fs::create_dir_all(src.join("data"))?;
    fs::create_dir_all(game.join("data"))?;
    fs::create_dir(&outside)?;
    fs::write(src.join("data/file"), b"new")?;
    let p = prepare(&src, &game)?;
    let report = p.publish(&Cancellation::default(), |_, _| {
        assert!(std::process::Command::new("mount")
            .arg("--bind")
            .arg(&outside)
            .arg(game.join("data"))
            .status()?
            .success());
        Ok(())
    });
    assert!(report.result.is_err() && !report.review);
    assert_eq!(report.done, Counts::default());
    assert!(outside.read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn equivalent_name_in_rename_window_keeps_counts_and_evidence() -> Result<()> {
    for action in [Action::Add, Action::Replace, Action::CreateDirectory] {
        let (_temp, src, game) = fixture()?;
        if action == Action::CreateDirectory {
            fs::create_dir(src.join("a"))?;
        } else {
            fs::write(src.join("a"), b"new")?;
        }
        if action == Action::Replace {
            fs::write(game.join("a"), b"old")?;
        }
        let p = prepare(&src, &game)?;
        let stage = p.stage().path.clone();
        let alias = game.join("A");
        publish::race::inject(false, move || fs::write(alias, b"racer").unwrap());
        let report = publish(p);
        assert!(
            report.result.is_err() && report.review,
            "{action:?}: {report:?}"
        );
        assert_eq!(
            report.done,
            Counts {
                directories: usize::from(action == Action::CreateDirectory),
                added: usize::from(action == Action::Add),
                replaced: usize::from(action == Action::Replace),
            }
        );
        assert_eq!(fs::read(game.join("A"))?, b"racer");
        assert!(stage.is_dir());
        if action == Action::CreateDirectory {
            assert!(game.join("a").is_dir());
        } else {
            assert_eq!(fs::read(game.join("a"))?, b"new");
        }
        if action == Action::Replace {
            assert_eq!(fs::read(stage.join("0"))?, b"old");
        }
    }
    Ok(())
}

#[test]
fn cancelled_partial_publication_still_checks_equivalent_names() -> Result<()> {
    let (_temp, src, game) = fixture()?;
    fs::write(src.join("a"), b"new")?;
    fs::write(src.join("b"), b"later")?;
    let p = prepare(&src, &game)?;
    let alias = game.join("A");
    let cancel = Cancellation::default();
    let token = cancel.clone();
    publish::race::inject(false, move || {
        fs::write(alias, b"racer").unwrap();
        token.cancel();
    });
    let report = p.publish(&cancel, |_, _| Ok(()));
    assert!(report.result.is_err() && report.review, "{report:?}");
    assert_eq!(report.done.added, 1);
    assert!(!game.join("b").exists());
    Ok(())
}

#[test]
fn preview_rejects_unsafe_staging_and_target_modes() -> Result<()> {
    let (temp, src, game) = fixture()?;
    fs::create_dir(src.join("data"))?;
    fs::create_dir(game.join("data"))?;
    fs::write(src.join("data/file"), b"new")?;
    fs::write(game.join("data/file"), b"old")?;
    let cancel = Cancellation::default();
    let (f, ids) = select(&src, &cancel)?;
    let target = Target {
        game: &game,
        origin: &RootIdentity::capture(&game)?,
        subdirectory: None,
    };
    let preview = || f.preview(None, &ids, target, &cancel);
    for (path, mode) in [
        (temp.path().to_owned(), 0o775),
        (game.clone(), 0o777),
        (game.join("data"), 0o775),
        (game.join("data"), 0o555),
        (game.join("data/file"), 0o664),
        (game.join("data/file"), 0o4755),
        (game.join("data/file"), 0o200),
    ] {
        let original = fs::metadata(&path)?.permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        let result = preview();
        fs::set_permissions(&path, original)?;
        assert!(result.is_err(), "unexpected preview for {path:?} {mode:o}");
    }
    // Traversal alone doesn't need write permission. The file's parent does.
    fs::set_permissions(&game, fs::Permissions::from_mode(0o555))?;
    let plan = preview()?;
    let p = f.prepare(None, &ids, target, &plan, &cancel, || Ok(()))?;
    publish(p).result?;
    fs::set_permissions(&game, fs::Permissions::from_mode(0o755))?;
    assert_eq!(fs::read(game.join("data/file"))?, b"new");
    Ok(())
}

#[test]
fn coarse_source_binds_selected_contents_across_preview_and_copy() -> Result<()> {
    let (_temp, src, game) = fixture()?;
    let path = src.join("a");
    fs::write(&path, b"old")?;
    fs::write(src.join("skip"), b"unselected")?;
    let cancel = Cancellation::default();
    let (mut folder, ids) = select(&src, &cancel)?;
    folder.live_stamps = false;
    let ids = &ids[..1];
    let target = Target {
        game: &game,
        origin: &RootIdentity::capture(&game)?,
        subdirectory: None,
    };
    let approved = folder.preview(None, ids, target, &cancel)?;
    assert!(approved.selected_digest.is_some());
    let time = fs::metadata(&path)?.modified()?;
    fs::write(&path, b"new")?;
    fs::File::open(&path)?.set_modified(time)?;
    // Model a filesystem that cannot distinguish the two ctimes. Keep
    // identity, size, mode, mtime and the original selection unchanged.
    let observed = Stamp::of(&fs::metadata(&path)?);
    let member = &mut Arc::get_mut(&mut folder.index).unwrap().members[ids[0].slot];
    assert!(observed.same_after_rename(member.stamp.unwrap()));
    member.stamp = Some(observed);
    let fresh = folder.preview(None, ids, target, &cancel)?;
    assert_eq!(fresh.changes, approved.changes);
    assert_ne!(fresh.selected_digest, approved.selected_digest);
    let error = folder
        .prepare(None, ids, target, &approved, &cancel, || Ok(()))
        .err()
        .unwrap();
    assert_eq!(issue(&error), Issue::SourceChanged);
    // A change after rebuilding the preview must also fail the copy check.
    let mut stage = stage::Stage::new(&approved)?;
    assert_eq!(
        issue(&stage.fill(&folder, &approved, &cancel).unwrap_err()),
        Issue::SourceChanged
    );
    stage.clean()?;
    let token = cancel.clone();
    let worker = cancel.clone().with_progress(Some(Arc::new(move |p| {
        if p.phase == WorkPhase::VerifySource {
            assert_eq!(p.bytes, 3);
            token.cancel();
        }
    })));
    assert_eq!(
        issue(&folder.preview(None, ids, target, &worker).unwrap_err()),
        Issue::Cancelled
    );
    assert!(game.read_dir()?.next().is_none());
    let cancel = Cancellation::default();
    let p = folder.prepare(None, ids, target, &fresh, &cancel, || Ok(()))?;
    publish(p).result?;
    assert_eq!(fs::read(game.join("a"))?, b"new");
    assert!(!game.join("skip").exists());
    Ok(())
}

#[test]
fn final_name_budget_includes_new_entries_once_per_modified_parent() -> Result<()> {
    let (_temp, src, game) = fixture()?;
    let cancel = Cancellation::default();
    for i in 0..8 {
        fs::write(src.join(format!("new{i}")), b"new")?;
        fs::write(game.join(format!("prior{i}")), b"prior")?;
    }
    let folder = Folder::scan(
        &src,
        &RootIdentity::capture(&src)?,
        Limits {
            entries: 8,
            ..Default::default()
        },
        &cancel,
    )?;
    let ids: Vec<_> = folder
        .index()
        .children(None)?
        .iter()
        .map(|m| m.id)
        .collect();
    let target = Target {
        game: &game,
        origin: &RootIdentity::capture(&game)?,
        subdirectory: None,
    };
    let plan = folder.preview(None, &ids, target, &cancel)?;
    let report = publish(folder.prepare(None, &ids, target, &plan, &cancel, || Ok(()))?);
    report.result?;
    assert_eq!(report.done.added, 8);
    assert_eq!(game.read_dir()?.count(), 16);
    Ok(())
}

#[test]
fn racing_creation_cannot_be_overwritten() -> Result<()> {
    let (_temp, src, game) = fixture()?;
    fs::write(src.join("a"), b"new")?;
    let p = prepare(&src, &game)?;
    let a = game.join("a");
    publish::race::inject(false, move || fs::write(a, b"other").unwrap());
    let report = publish(p);
    assert_eq!(issue(&report.result.unwrap_err()), Issue::Conflict);
    assert!(!report.review);
    assert_eq!(report.done, Counts::default());
    assert_eq!(fs::read(game.join("a"))?, b"other");
    Ok(())
}

#[test]
fn exchange_corrects_only_when_new_destination_is_still_ours() -> Result<()> {
    for changed_again in [true, false] {
        let (temp, src, game) = fixture()?;
        fs::write(src.join("a"), b"new")?;
        fs::write(game.join("a"), b"old")?;
        let p = prepare(&src, &game)?;
        let stage = p.stage().path.clone();
        let a = game.join("a");
        let older = temp.path().join("older");
        publish::race::inject(false, move || {
            fs::rename(&a, older).unwrap();
            fs::write(a, b"racer").unwrap();
        });
        if changed_again {
            let a = game.join("a");
            publish::race::inject(true, move || fs::write(a, b"latest").unwrap());
        }
        let report = publish(p);
        assert!(report.result.is_err());
        assert_eq!(report.done, Counts::default());
        assert_eq!(report.review, changed_again);
        assert_eq!(fs::read(temp.path().join("older"))?, b"old");
        if changed_again {
            assert_eq!(fs::read(game.join("a"))?, b"latest");
            assert_eq!(fs::read(stage.join("0"))?, b"racer");
        } else {
            assert_eq!(fs::read(game.join("a"))?, b"racer");
            assert!(!stage.exists());
        }
    }
    Ok(())
}

#[test]
fn cancellation_mid_exchange_finishes_verification_and_counts_only_committed_files() -> Result<()> {
    let (_temp, src, game) = fixture()?;
    fs::write(src.join("a"), b"new")?;
    fs::write(src.join("b"), b"later")?;
    fs::write(game.join("a"), b"old")?;
    let p = prepare(&src, &game)?;
    let token = Cancellation::default();
    let cancel = token.clone();
    publish::race::inject(true, move || cancel.cancel());
    let report = p.publish(&token, |_, _| Ok(()));
    assert_eq!(issue(&report.result.unwrap_err()), Issue::Cancelled);
    assert_eq!(
        report.done,
        Counts {
            replaced: 1,
            ..Default::default()
        }
    );
    assert!(!report.review);
    assert_eq!(fs::read(game.join("a"))?, b"new");
    assert!(!game.join("b").exists());
    Ok(())
}
