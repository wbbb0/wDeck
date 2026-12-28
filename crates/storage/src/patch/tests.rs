use super::*;
use crate::{issue, tree::TreeWalk, WorkOptions, WorkPhase};
use std::{
    fs,
    os::unix::{ffi::OsStringExt, fs::symlink, net::UnixListener},
};

fn scan(path: &Path) -> Result<Folder> {
    Folder::scan(
        path,
        &RootIdentity::capture(path)?,
        Limits::default(),
        &Cancellation::default(),
    )
}

fn child(index: &Index, parent: Option<MemberId>, name: &str) -> MemberId {
    index
        .children(parent)
        .unwrap()
        .iter()
        .find(|m| m.path.file_name().unwrap() == name)
        .unwrap()
        .id
}

fn root<'a>(game: &'a Path, origin: &'a RootIdentity) -> Target<'a> {
    Target {
        game,
        origin,
        subdirectory: None,
    }
}

#[test]
fn preview_keeps_selected_layer_and_merges_only_exact_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("patch");
    let game = temp.path().join("game");
    fs::create_dir_all(src.join("Steam版/Data/scenario"))?;
    fs::write(src.join("Steam版/Data/scenario/a.dat"), b"new")?;
    fs::write(src.join("Steam版/patch.xp3"), b"xx")?;
    fs::write(src.join("Steam版/说明.txt"), b"skip")?;
    fs::create_dir_all(game.join("Data/scenario"))?;
    fs::create_dir(game.join("Game"))?;
    fs::write(game.join("Data/scenario/a.dat"), b"old")?;
    fs::write(game.join("Data/keep"), b"untouched")?;
    let folder = scan(&src)?;
    let index = folder.index();
    let p = Some(child(index, None, "Steam版"));
    let data = child(index, p, "Data");
    let patch = child(index, p, "patch.xp3");
    let scenario = child(index, Some(data), "scenario");
    let cancel = Cancellation::default();
    let origin = RootIdentity::capture(&game)?;
    let target = root(&game, &origin);
    let preview = folder.preview(p, &[patch, data], target, &cancel)?;
    assert_eq!(
        (
            preview.added,
            preview.replaced,
            preview.directories,
            preview.bytes
        ),
        (1, 1, 2, 5)
    );
    assert!(preview.peak_bytes >= preview.bytes);
    assert_eq!(
        preview
            .changes
            .iter()
            .map(|c| (c.destination.to_str().unwrap(), c.action))
            .collect::<Vec<_>>(),
        [
            ("Data", Action::MergeDirectory),
            ("Data/scenario", Action::MergeDirectory),
            ("Data/scenario/a.dat", Action::Replace),
            ("patch.xp3", Action::Add)
        ]
    );
    assert_eq!(preview, folder.preview(p, &[data, patch], target, &cancel)?);
    let sub = RootIdentity::capture(&game.join("Game"))?;
    let other = Target {
        subdirectory: Some((Path::new("Game"), &sub)),
        ..target
    };
    let redirected = folder.preview(p, &[data, patch], other, &cancel)?;
    assert_eq!((redirected.added, redirected.replaced), (2, 0));
    assert!(redirected
        .changes
        .iter()
        .all(|c| c.destination.starts_with("Game")));
    assert_eq!(
        redirected.changes[2].destination,
        Path::new("Game/Data/scenario/a.dat")
    );
    let stripped = folder.preview(Some(data), &[scenario], target, &cancel)?;
    assert_eq!(stripped.changes[1].destination, Path::new("scenario/a.dat"));
    assert_eq!(fs::read(game.join("Data/scenario/a.dat"))?, b"old");
    assert_eq!(fs::read(game.join("Data/keep"))?, b"untouched");
    assert!(!game.join("patch.xp3").exists());
    assert_eq!(fs::read_dir(game.join("Game"))?.count(), 0);
    assert_eq!(fs::read(src.join("Steam版/Data/scenario/a.dat"))?, b"new");
    for bad in [&[][..], &[data, data], &[data, scenario], &[scenario]] {
        assert!(folder.preview(p, bad, target, &cancel).is_err());
    }
    assert!(index.children(Some(patch)).is_err());
    let stale = scan(&src)?;
    assert!(stale.index().member(data).is_err());
    assert!(stale.preview(p, &[patch], target, &cancel).is_err());
    Ok(())
}

#[test]
fn select_all_spans_pages_and_includes_dot_files_and_empty_directories() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("patch");
    let game = temp.path().join("game");
    fs::create_dir_all(src.join(".empty"))?;
    fs::create_dir(&game)?;
    fs::write(src.join(".hidden"), b"h")?;
    for i in 0..131 {
        fs::write(src.join(format!("{i:03}")), b"v")?;
    }
    let folder = scan(&src)?;
    let origin = RootIdentity::capture(&game)?;
    let target = root(&game, &origin);
    let rows = folder.index().children(None)?;
    assert_eq!(rows.len(), 133);
    assert!(folder.index().retained_bytes() >= std::mem::size_of_val(rows));
    let mut selected: Vec<_> = rows.chunks(32).flatten().map(|m| m.id).collect();
    let all = folder.preview(None, &selected, target, &Cancellation::default())?;
    assert_eq!((all.added, all.directories), (132, 1));
    assert_eq!(all.changes[0].action, Action::CreateDirectory);
    assert_eq!(all.changes[0].destination, Path::new(".empty"));
    let removed = selected.remove(96);
    let remaining = folder.preview(None, &selected, target, &Cancellation::default())?;
    assert_eq!(remaining.added, 131);
    assert!(!remaining.changes.iter().any(|c| c.member == removed));
    assert!(remaining
        .changes
        .iter()
        .any(|c| c.destination == Path::new(".hidden")));
    assert_eq!(fs::read_dir(game)?.count(), 0);
    Ok(())
}

#[test]
fn archive_requires_complete_valid_headers_and_counts_implicit_parents() -> Result<()> {
    let cancel = Cancellation::default();
    let read = |names: &[(&str, Option<u64>)]| {
        Index::from_archive(
            names.iter().copied().map(Ok),
            names.len(),
            Limits::default(),
            &cancel,
        )
    };
    let index = read(&[
        ("a\\b\\c", Some(0)),
        ("a/", None),
        ("a/empty/", None),
        (".x", Some(1)),
    ])?;
    let a = Some(child(&index, None, "a"));
    assert_eq!(index.children(a)?.len(), 2);
    let b = Some(child(&index, a, "b"));
    assert_eq!(index.children(b)?[0].bytes, Some(0));
    assert!(index.children(Some(child(&index, a, "empty")))?.is_empty());
    for entries in [
        [("A/X", Some(1)), ("a/Y", Some(1))],
        [("foo/", None), ("foo", None)],
        [("d/f", Some(0)), ("d", Some(0))],
        [("d", Some(0)), ("d/f", Some(0))],
        [("d/f", Some(0)), ("d\\f", Some(0))],
        [("e\u{301}", Some(0)), ("É", Some(0))],
    ] {
        assert!(read(&entries).is_err());
    }
    for name in [
        "..\\evil",
        "d/../evil",
        "/abs",
        "x//y",
        "NUL",
        "C:\\evil",
        "d/./f",
        "",
    ] {
        assert!(read(&[(name, Some(1))]).is_err());
    }
    assert!(read(&[]).is_err());
    for count in [0, 2] {
        assert!(
            Index::from_archive([Ok(("f", Some(1)))], count, Limits::default(), &cancel).is_err()
        );
    }
    assert!(Index::from_archive(
        [Ok(("f", Some(1))), Err(changed())],
        2,
        Limits::default(),
        &cancel
    )
    .is_err());
    for limits in [
        Limits {
            entries: 2,
            ..Default::default()
        },
        Limits {
            depth: 2,
            ..Default::default()
        },
        Limits {
            bytes: 1,
            ..Default::default()
        },
    ] {
        let e = Index::from_archive([Ok(("a/b/c", Some(2)))], 1, limits, &cancel)
            .err()
            .unwrap();
        assert_eq!(issue(&e), Issue::Limit);
    }
    let mut paths = ArchivePaths::new(Limits::default(), 3);
    assert_eq!(
        issue(&paths.reserve(Path::new("a/b"), Some(0)).unwrap_err()),
        Issue::Limit
    );
    Ok(())
}

#[test]
fn unsafe_or_unreadable_names_and_types_never_yield_partial_indexes() -> Result<()> {
    for kind in [
        "case",
        "unicode",
        "encoding",
        "link",
        "hard",
        "socket",
        "special-name",
    ] {
        let temp = tempfile::tempdir()?;
        let path = temp.path();
        fs::write(path.join("safe"), b"data")?;
        let mut listener = None;
        match kind {
            "case" => fs::create_dir(path.join("SAFE"))?,
            "unicode" => {
                fs::create_dir(path.join("é"))?;
                fs::create_dir(path.join("e\u{301}"))?;
            }
            "encoding" => fs::write(path.join(OsString::from_vec(vec![255])), b"")?,
            "link" => symlink("safe", path.join("link"))?,
            "hard" => fs::hard_link(path.join("safe"), path.join("alias"))?,
            "socket" => listener = Some(UnixListener::bind(path.join("sock"))?),
            _ => fs::write(path.join("NUL.txt"), b"")?,
        }
        assert!(scan(path).is_err(), "{kind}");
        drop(listener);
    }
    Ok(())
}

#[test]
fn cancellation_limits_and_root_replacement_invalidate_the_whole_scan() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("patch");
    fs::create_dir_all(src.join("d"))?;
    fs::write(src.join("d/f"), b"ab")?;
    let origin = RootIdentity::capture(&src)?;
    for limits in [
        Limits {
            entries: 1,
            ..Default::default()
        },
        Limits {
            bytes: 1,
            ..Default::default()
        },
        Limits {
            depth: 1,
            ..Default::default()
        },
        Limits {
            depth: 65,
            ..Default::default()
        },
    ] {
        assert_eq!(
            issue(
                &Folder::scan(&src, &origin, limits, &Cancellation::default())
                    .err()
                    .unwrap()
            ),
            Issue::Limit
        );
    }
    let options = WorkOptions::default();
    let cancel = Cancellation::default();
    let mut walk = TreeWalk::index(&options, &cancel, WorkPhase::Scan);
    walk.limit_index_paths(3);
    assert_eq!(
        issue(
            &walk
                .visit_dir(&Dir::open(&src)?, Path::new(""), None)
                .unwrap_err()
        ),
        Issue::Limit
    );
    let token = cancel.clone();
    let worker = cancel
        .clone()
        .with_progress(Some(std::sync::Arc::new(move |_| token.cancel())));
    assert_eq!(
        issue(
            &Folder::scan(&src, &origin, Limits::default(), &worker)
                .err()
                .unwrap()
        ),
        Issue::Cancelled
    );
    let folder = scan(&src)?;
    fs::rename(&src, temp.path().join("prior"))?;
    fs::create_dir(&src)?;
    assert!(folder.verify(&Cancellation::default()).is_err());
    assert!(Folder::scan(&src, &origin, Limits::default(), &Cancellation::default()).is_err());
    Ok(())
}

#[test]
fn source_and_destinations_cannot_overlap_or_traverse_aliases() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let game = temp.path().join("game");
    let src = temp.path().join("patch");
    fs::create_dir_all(game.join("sub"))?;
    fs::create_dir_all(src.join("empty"))?;
    fs::write(src.join("file"), b"new")?;
    symlink("sub", game.join("alias"))?;
    let folder = scan(&src)?;
    let f = child(folder.index(), None, "file");
    let cancel = Cancellation::default();
    for dest in [&src, &src.join("empty"), temp.path()] {
        let origin = RootIdentity::capture(dest)?;
        assert_eq!(
            issue(
                &folder
                    .preview(None, &[f], root(dest, &origin), &cancel)
                    .unwrap_err()
            ),
            Issue::Conflict
        );
    }
    let origin = RootIdentity::capture(&game)?;
    let sub = RootIdentity::capture(&game.join("sub"))?;
    let target = root(&game, &origin);
    for name in [
        "alias", "SUB", "sub/..", "../patch", "/", "sub//d", "missing",
    ] {
        assert!(
            folder
                .preview(
                    None,
                    &[f],
                    Target {
                        subdirectory: Some((Path::new(name), &sub)),
                        ..target
                    },
                    &cancel
                )
                .is_err(),
            "{name}"
        );
    }
    fs::rename(game.join("sub"), game.join("prior"))?;
    fs::create_dir(game.join("sub"))?;
    assert!(folder
        .preview(
            None,
            &[f],
            Target {
                subdirectory: Some((Path::new("sub"), &sub)),
                ..target
            },
            &cancel
        )
        .is_err());
    fs::rename(&game, temp.path().join("old"))?;
    fs::create_dir(&game)?;
    assert!(folder.preview(None, &[f], target, &cancel).is_err());
    Ok(())
}

#[test]
#[ignore = "requires a private mount namespace with a disposable bind mount"]
fn reject_bind_alias_and_nested_mount() -> Result<()> {
    let base = PathBuf::from(std::env::var_os("WD_PATCH_FIXTURE").expect("fixture root"));
    let source = base.join("source");
    let alias = base.join("game/alias");
    let game = base.join("game");
    let folder = scan(&source)?;
    let selected = child(folder.index(), None, "alias");
    let cancel = Cancellation::default();
    assert_eq!(
        issue(
            &folder
                .preview(
                    None,
                    &[selected],
                    root(&alias, &RootIdentity::capture(&alias)?),
                    &cancel
                )
                .unwrap_err()
        ),
        Issue::Conflict
    );
    assert!(scan(&game).is_err());
    let other = scan(&base.join("other"))?;
    let nested = child(other.index(), None, "alias");
    assert!(other
        .preview(
            None,
            &[nested],
            root(&game, &RootIdentity::capture(&game)?),
            &cancel
        )
        .is_err());
    Ok(())
}

#[test]
fn ambiguous_or_unsafe_targets_are_blocked_without_writes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("patch");
    fs::create_dir_all(src.join("folder"))?;
    fs::write(src.join("file"), b"new")?;
    let folder = scan(&src)?;
    let ids: Vec<_> = folder
        .index()
        .children(None)?
        .iter()
        .map(|m| m.id)
        .collect();
    for variant in [
        "case",
        "both",
        "link",
        "socket",
        "hard",
        "directory",
        "file",
    ] {
        let game = temp.path().join(variant);
        fs::create_dir(&game)?;
        let file = game.join("file");
        let mut listener = None;
        match variant {
            "case" => fs::write(game.join("FILE"), b"old")?,
            "both" => {
                fs::write(&file, b"old")?;
                fs::write(game.join("FILE"), b"old")?;
            }
            "link" => symlink("../patch/file", &file)?,
            "socket" => listener = Some(UnixListener::bind(&file)?),
            "hard" => {
                fs::write(&file, b"old")?;
                fs::hard_link(&file, game.join("other"))?;
            }
            "directory" => fs::create_dir(&file)?,
            _ => fs::write(game.join("folder"), b"old")?,
        };
        let origin = RootIdentity::capture(&game)?;
        let err = folder
            .preview(None, &ids, root(&game, &origin), &Cancellation::default())
            .unwrap_err();
        assert_eq!(issue(&err), Issue::Conflict, "{variant}");
        assert!(err.downcast_ref::<ConflictAt>().is_some(), "{variant}");
        drop(listener);
    }
    assert_eq!(fs::read(src.join("file"))?, b"new");
    Ok(())
}

#[test]
#[ignore = "requires a private mount namespace and mount --bind"]
fn last_callback_bind_over_scanned_child_invalidates_preview() -> Result<()> {
    // Run the bind in a new private namespace. The parent owns the temporary
    // tree and only removes it after the child and its mounts are gone.
    const FIXTURE: &str = "WD_PATCH_LATE_MOUNT";
    let Some(base) = std::env::var_os(FIXTURE) else {
        let temp = tempfile::tempdir()?;
        let status = std::process::Command::new("unshare")
            .args(["--mount", "--propagation", "private"])
            .arg(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "patch::tests::last_callback_bind_over_scanned_child_invalidates_preview",
                "--nocapture",
            ])
            .env(FIXTURE, temp.path())
            .status()?;
        assert!(status.success());
        return Ok(());
    };
    let base = PathBuf::from(base);
    let source = base.join("source");
    let game = base.join("game");
    let overlay = base.join("overlay");
    let nested = source.join("data");
    fs::create_dir_all(&nested)?;
    fs::create_dir(&game)?;
    fs::create_dir(&overlay)?;
    fs::write(nested.join("one"), b"old")?;
    fs::write(overlay.join("one"), b"other bytes")?;
    let folder = scan(&source)?;
    let selected = child(folder.index(), None, "data");
    let origin = RootIdentity::capture(&game)?;
    let unrelated = base.join("unrelated");
    fs::create_dir(&unrelated)?;
    let elsewhere = overlay.clone();
    let other = Cancellation::default().with_progress(Some(std::sync::Arc::new(move |p| {
        if p.phase == WorkPhase::Scan && p.entries == 2 {
            assert!(std::process::Command::new("mount")
                .arg("--bind")
                .arg(&elsewhere)
                .arg(&unrelated)
                .status()
                .unwrap()
                .success());
        }
    })));
    assert_eq!(
        folder
            .preview(None, &[selected], root(&game, &origin), &other)?
            .bytes,
        3
    );
    let worker = Cancellation::default().with_progress(Some(std::sync::Arc::new(move |p| {
        if p.phase == WorkPhase::Scan && p.entries == 2 {
            assert!(std::process::Command::new("mount")
                .arg("--bind")
                .arg(&overlay)
                .arg(&nested)
                .status()
                .unwrap()
                .success());
        }
    })));
    let result = folder.preview(None, &[selected], root(&game, &origin), &worker);
    assert_eq!(fs::read(source.join("data/one"))?, b"other bytes");
    assert_eq!(Stamp::of(&fs::metadata(&source)?), folder.stamp);
    assert_eq!(issue(&result.unwrap_err()), Issue::SourceChanged);
    assert!(game.read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn preview_rejects_in_place_rewrite_from_last_scan_callback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("patch");
    let game = temp.path().join("game");
    fs::create_dir(&src)?;
    fs::create_dir(&game)?;
    let file = src.join("one");
    fs::write(&file, b"old")?;
    let folder = scan(&src)?;
    let id = child(folder.index(), None, "one");
    let origin = RootIdentity::capture(&game)?;
    let worker = Cancellation::default().with_progress(Some(std::sync::Arc::new(move |p| {
        if p.phase == WorkPhase::Scan && p.entries == 1 {
            fs::write(&file, b"new bytes").unwrap();
        }
    })));
    let result = folder.preview(None, &[id], root(&game, &origin), &worker);
    assert_eq!(fs::read(src.join("one"))?, b"new bytes");
    assert_eq!(Stamp::of(&fs::metadata(&src)?), folder.stamp);
    assert_eq!(issue(&result.unwrap_err()), Issue::SourceChanged);
    assert!(game.read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn watch_exhaustion_rechecks_every_member_after_the_last_callback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("patch");
    let game = temp.path().join("game");
    fs::create_dir(&src)?;
    fs::create_dir(&game)?;
    // Root plus 4096 children exceeds Changes' per-operation watch budget.
    for n in 0..4096 {
        fs::create_dir(src.join(n.to_string()))?;
    }
    let file = src.join("0/unselected");
    fs::write(&file, b"old")?;
    let folder = scan(&src)?;
    let id = child(folder.index(), None, "1");
    let origin = RootIdentity::capture(&game)?;
    let cancel = Cancellation::default();
    assert!(folder.begin_check(&cancel)?.is_none());
    let preview = |token: &Cancellation| folder.preview(None, &[id], root(&game, &origin), token);
    assert_eq!(preview(&cancel)?.directories, 1);
    let worker = cancel.with_progress(Some(std::sync::Arc::new(move |p| {
        if p.phase == WorkPhase::Scan && p.entries == 4097 {
            fs::write(&file, b"changed").unwrap();
        }
    })));
    assert_eq!(issue(&preview(&worker).unwrap_err()), Issue::SourceChanged);
    assert!(game.read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn source_check_lives_until_plan_completion_and_obeys_cancellation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("one");
    fs::write(&file, b"old")?;
    let folder = scan(temp.path())?;
    let cancel = Cancellation::default();
    let changes = folder.begin_check(&cancel)?;
    fs::write(&file, b"after scan")?;
    assert_eq!(
        issue(&folder.finish_check(changes.as_ref(), &cancel).unwrap_err()),
        Issue::SourceChanged
    );
    let token = cancel.clone();
    let worker = cancel
        .clone()
        .with_progress(Some(std::sync::Arc::new(move |_| token.cancel())));
    let fresh = scan(temp.path())?;
    assert_eq!(issue(&fresh.verify(&worker).unwrap_err()), Issue::Cancelled);
    assert_eq!(
        issue(&fresh.finish_check(None, &cancel).unwrap_err()),
        Issue::Cancelled
    );
    Ok(())
}

#[test]
fn cancellation_precedes_materializing_members_or_handling_archive_eof() {
    let cancel = Cancellation::default();
    cancel.cancel();
    let entries = std::iter::once_with(|| panic!("must not build a cancelled index"));
    assert_eq!(
        issue(
            &Index::new(Limits::default(), entries, &cancel)
                .err()
                .unwrap()
        ),
        Issue::Cancelled
    );

    let cancel = Cancellation::default();
    let eof = std::iter::from_fn(|| {
        cancel.cancel();
        None::<Result<(&str, Option<u64>)>>
    });
    let headers = std::iter::once(Ok(("a", Some(1)))).chain(eof);
    // Even a short EOF must honor cancellation before validation and sorting.
    assert_eq!(
        issue(
            &Index::from_archive(headers, 2, Limits::default(), &cancel)
                .err()
                .unwrap()
        ),
        Issue::Cancelled
    );
}

#[test]
fn metadata_is_rechecked_even_for_unselected_siblings_and_identical_counts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let src = temp.path().join("patch");
    let game = temp.path().join("game");
    fs::create_dir_all(src.join("untouched"))?;
    fs::create_dir_all(game.join("d"))?;
    fs::create_dir_all(src.join("d"))?;
    fs::write(src.join("untouched/skip"), b"skip")?;
    fs::write(src.join("d/file"), b"new")?;
    fs::write(game.join("d/file"), b"old")?;
    let origin = RootIdentity::capture(&game)?;
    let folder = scan(&src)?;
    let id = child(folder.index(), None, "d");
    let cancel = Cancellation::default();
    let preview = || folder.preview(None, &[id], root(&game, &origin), &cancel);
    let before = preview()?;
    fs::rename(game.join("d/file"), temp.path().join("prior"))?;
    fs::write(game.join("d/file"), b"old")?;
    let after = preview()?;
    assert_eq!(before.replaced, after.replaced);
    assert_ne!(before, after);
    fs::write(src.join("untouched/skip"), b"changed")?;
    assert_eq!(issue(&preview().unwrap_err()), Issue::SourceChanged);
    Ok(())
}
