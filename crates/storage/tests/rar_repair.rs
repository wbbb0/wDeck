//! Opt-in real recovery fixtures. See docs/plans/rar-recovery.md for generation.
use anyhow::{ensure, Context};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use wdeck_storage::*;

fn env(name: &str) -> PathBuf {
    std::env::var_os(name)
        .expect("missing fixture variable")
        .into()
}

fn options(password: Option<&str>) -> Result<WorkOptions> {
    Ok(WorkOptions {
        rar: Some(RarBackend {
            bubblewrap: env("WD_TEST_BWRAP"),
            library: env("WD_TEST_LIBUNRAR"),
            worker: env!("CARGO_BIN_EXE_wdeck-rar-worker").into(),
        }),
        password: password
            .map(|s| SessionPassword::new(s.to_owned()).map(Arc::new))
            .transpose()?,
        ..Default::default()
    })
}
fn source(root: &Path, part: usize, encrypted: bool, ext: &str) -> PathBuf {
    let stem = if encrypted {
        "protected/Other"
    } else {
        "meta/Name"
    };
    root.join(format!("{stem}.part{part}.{ext}"))
}
fn db() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    install_schema(&db)?;
    Ok(db)
}

#[test]
fn volume_evidence_is_bounded_and_selection_is_required() -> Result<()> {
    let set = |names: &[&str]| {
        archive_volumes(
            names.iter().map(Into::into).collect(),
            "n.part02.rar".as_ref(),
        )
    };
    let good = set(&[
        "n.part02.rar",
        "n.part1.rev",
        "n.part02.rev",
        "n.part3.tmp",
        "n.part02.txt",
        "n.rev",
        "nn.part1.rev",
    ])?;
    assert!(good.missing);
    assert_eq!(good.recovery.len(), 2);
    assert_eq!(good.data[0].1, "archive.part02.rar");
    assert_eq!(good.recovery[0].1, "archive.part01.rev");
    for names in [
        &["n.part01.rar", "n.part1.rev"][..],
        &["n.part02.rar", "nn.part1.rev"],
        &["n.part02.rar", "n.part1.rev", "N.part01.rev"],
        &["n.part02.rar", "n.part999999.rev"],
    ] {
        assert!(set(names).is_err());
    }
    Ok(())
}

#[test]
#[ignore = "real RAR5 data, recovery attachments, native decoder and repair helper"]
fn sealed_recovery_prefers_added_originals_and_rejects_changed_local_files() -> Result<()> {
    for tamper in [true, false] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let fixture = env("WD_TEST_RAR_REPAIR");
        let id = JobId::new_v4();
        let source_path =
            download::input_path(root, id, ImportMode::ExtractRar, false, "sample.part1.rar")?;
        let db = db()?;
        let job = create_prepared_idempotent(
            &db,
            id,
            prepare_job_creation_with_source_kind(
                ImportPlan {
                    source: source_path.clone(),
                    library_root: root.to_owned(),
                    destination: Some("OTHER/Game".into()),
                    mode: ImportMode::ExtractRar,
                },
                None,
                Some(SourceKind::File),
            )?,
        )?;
        let mut options = options(None)?;
        let local = source_path.with_file_name("archive.part2.rar");
        if tamper {
            options.progress = Some(Arc::new(move |p| {
                if p.download.is_some_and(|d| d.completed) {
                    let mut data = fs::read(&local).unwrap();
                    data[100] ^= 2;
                    fs::write(&local, data).unwrap();
                }
            }));
        }
        let mut calls = 0;
        let result =
            download::prepare_recoverable(&job, &options, &Cancellation::default(), &[], |sink| {
                calls += 1;
                ensure!(!sink.recovery_volumes(), "unneeded parity read");
                let end = if sink.recovering() { 4 } else { 3 };
                let slots: BTreeMap<_, _> = (1..=end)
                    .map(|i| (PathBuf::from(format!("archive.part{i}.rar")), [i as u8; 32]))
                    .collect();
                sink.archive_identity(slots.clone())?;
                for (index, path) in slots.keys().enumerate() {
                    if sink.sealed(path) {
                        continue;
                    }
                    let mut bytes = fs::read(source(&fixture, index + 1, false, "rar"))?;
                    if index == 0 && !tamper {
                        bytes[65_536] ^= 0xf2;
                    }
                    sink.file(path, |out| out(&bytes))?;
                }
                Ok(())
            });
        if tamper {
            assert_eq!(issue(&result.unwrap_err()), Issue::SourceChanged);
            assert_eq!(calls, 1);
        } else {
            assert!(result?.archive_recovered());
            assert_eq!(calls, 2);
        }
    }
    Ok(())
}

#[derive(Default)]
struct Case {
    missing: Vec<usize>,
    extra: bool,
    bad: Option<(usize, usize)>,
    rev: usize,
    encrypted: bool,
    wrong_rev: bool,
    corrupt_rev: bool,
    wrong_password: bool,
    no_space: bool,
    cancel: bool,
}

fn exercise(case: Case, expected: std::result::Result<bool, Issue>) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let input = temp.path().join("Downloads");
    let library = temp.path().join("library");
    fs::create_dir(&input)?;
    fs::create_dir(&library)?;
    let root = env("WD_TEST_RAR_REPAIR");
    let mut original = BTreeMap::new();
    for i in 1..=4 {
        if !case.missing.contains(&i) {
            let mut bytes = fs::read(source(&root, i, case.encrypted, "rar"))?;
            if let Some((part, at)) = case.bad {
                if part == i {
                    bytes[at] ^= 0x84
                }
            }
            original.insert(input.join(format!("Owned.part{i}.rar")), bytes);
        }
        if i <= case.rev {
            let mut data = fs::read(source(&root, i, case.encrypted ^ case.wrong_rev, "rev"))?;
            if case.corrupt_rev {
                data[8] ^= 0x88;
            }
            original.insert(input.join(format!("Owned.part{i}.rev")), data);
        }
    }
    if case.extra {
        original.insert(
            input.join("Owned.part5.rar"),
            fs::read(source(&root, 1, true, "rar"))?,
        );
    }
    for (path, data) in &original {
        fs::write(path, data)?;
    }
    let db = db()?;
    let selected = if case.extra {
        5
    } else {
        (1..=4).find(|i| !case.missing.contains(i)).unwrap()
    };
    let job = create(
        &db,
        &ImportPlan {
            source: input.join(format!("Owned.part{selected}.rar")),
            library_root: library.clone(),
            destination: Some("OTHER/Game".into()),
            mode: ImportMode::ExtractRar,
        },
    )?;
    let cancel = Cancellation::default();
    let mut opts = options(if case.encrypted {
        Some(if case.wrong_password {
            "Wrong"
        } else {
            "Synthetic"
        })
    } else {
        None
    })?;
    if case.no_space {
        opts.limits.keep_free_bytes = u64::MAX / 2
    }
    let phases = Arc::new(Mutex::new(Vec::new()));
    let log = phases.clone();
    let stop = cancel.clone();
    opts.progress = Some(Arc::new(move |event| {
        let mut phases = log.lock().unwrap();
        if phases.last() != Some(&event.phase) {
            phases.push(event.phase)
        }
        if case.cancel && event.phase == WorkPhase::CheckRecovery {
            stop.cancel()
        }
    }));
    let prepared = prepare(&job, &opts, &cancel);
    let log = phases.lock().unwrap();
    match expected {
        Ok(repaired) => {
            let prepared = prepared.with_context(|| format!("phases {log:?}"))?;
            assert_eq!(prepared.archive_recovered(), repaired, "{log:?}");
            assert_eq!(log.contains(&WorkPhase::Reextract), repaired);
            record_prepared(&db, job.id, &prepared)?;
            let published = publish(&db, job.id, |_, _| Ok(()))?;
            assert_eq!(
                fs::read(published.path.join("fixture.bin"))?,
                fs::read(root.join("fixture.bin"))?
            );
            if repaired {
                let roots = MoveRoots::new(vec![input.clone()])?;
                let current = load(&db, job.id)?.unwrap();
                assert!(cleanup_sources(&current, &roots).is_empty());
                assert!(prepare_retirement(&current, &cancel, &[published.path], &roots).is_err());
            }
        }
        Err(reason) => {
            let err = prepared.unwrap_err();
            assert_eq!(issue(&err), reason, "{err:?}, phases {log:?}");
            assert!(!library.join("OTHER/Game").exists());
            if case.wrong_password || case.no_space {
                assert!(!log.contains(&WorkPhase::CheckRecovery));
            }
        }
    }
    for (path, data) in original {
        assert!(fs::read(path)? == data);
    }
    Ok(())
}

#[test]
#[ignore = "real RAR5 data, recovery attachments, native decoder and repair helper"]
fn real_repair_and_cleanup_protection() -> Result<()> {
    for missing in [vec![1], vec![2], vec![4], vec![1, 4]] {
        exercise(
            Case {
                missing: missing.clone(),
                rev: 2,
                ..Default::default()
            },
            Ok(true),
        )
        .with_context(|| format!("missing {missing:?}"))?;
    }
    exercise(
        Case {
            bad: Some((1, 0)),
            rev: 2,
            ..Default::default()
        },
        Ok(true),
    )?;
    exercise(
        Case {
            bad: Some((2, 65_536)),
            ..Default::default()
        },
        Ok(true),
    )
    .context("record only")?;
    exercise(
        Case {
            missing: vec![2],
            rev: 2,
            encrypted: true,
            ..Default::default()
        },
        Ok(true),
    )
    .context("encrypted")?;
    exercise(
        Case {
            rev: 2,
            wrong_rev: true,
            ..Default::default()
        },
        Ok(false),
    )?;
    Ok(())
}

#[test]
#[ignore = "real RAR5 data, recovery attachments, native decoder and repair helper"]
fn untrusted_or_inadequate_recovery_never_publishes() -> Result<()> {
    for case in [
        Case {
            missing: vec![1],
            extra: true,
            rev: 2,
            ..Default::default()
        },
        Case {
            missing: vec![1, 2],
            rev: 1,
            ..Default::default()
        },
        Case {
            missing: vec![2],
            rev: 2,
            wrong_rev: true,
            ..Default::default()
        },
        Case {
            missing: vec![1],
            rev: 2,
            corrupt_rev: true,
            ..Default::default()
        },
    ] {
        exercise(case, Err(Issue::MissingVolume))?;
    }
    exercise(
        Case {
            encrypted: true,
            wrong_password: true,
            rev: 2,
            ..Default::default()
        },
        Err(Issue::BadPassword),
    )?;
    exercise(
        Case {
            missing: vec![2],
            rev: 2,
            cancel: true,
            ..Default::default()
        },
        Err(Issue::Cancelled),
    )?;
    exercise(
        Case {
            missing: vec![2],
            rev: 2,
            no_space: true,
            ..Default::default()
        },
        Err(Issue::NoSpace),
    )?;
    Ok(())
}

#[test]
#[ignore = "real RAR5 data, recovery attachments, native decoder and repair helper"]
fn sealed_download_retries_only_attachments() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let fixture = env("WD_TEST_RAR_REPAIR");
    let db = db()?;
    let id = JobId::new_v4();
    let source_path =
        download::input_path(root, id, ImportMode::ExtractRar, false, "sample.part2.rar")?;
    assert!(source_path.ends_with("archive.part2.rar"));
    let job = create_prepared_idempotent(
        &db,
        id,
        prepare_job_creation_with_source_kind(
            ImportPlan {
                source: source_path.clone(),
                library_root: root.to_owned(),
                destination: Some("OTHER/Game".into()),
                mode: ImportMode::ExtractRar,
            },
            None,
            Some(SourceKind::File),
        )?,
    )?;
    let opts = options(None)?;
    let mut initial = 0;
    let mut supplement = 0;
    for attempt in 0..3 {
        let prepared =
            download::prepare_recoverable(&job, &opts, &Cancellation::default(), &[], |sink| {
                let recovering = sink.recovering();
                let mut proofs = BTreeMap::new();
                for i in 2..=4 {
                    proofs.insert(PathBuf::from(format!("archive.part{i}.rar")), [i as u8; 32]);
                }
                if recovering {
                    if !sink.recovery_volumes() {
                        return sink.archive_identity(proofs);
                    }
                    supplement += 1;
                    proofs.insert("archive.part1.rev".into(), [8; 32]);
                    if attempt == 1 {
                        proofs.insert("archive.part3.rar".into(), [42; 32]);
                    }
                    sink.archive_identity(proofs)?;
                    ensure!(sink.sealed(Path::new("archive.part2.rar")));
                    let data = fs::read(source(&fixture, 1, false, "rev"))?;
                    return sink.file(Path::new("archive.part1.rev"), |out| {
                        out(&data[..60])?;
                        if attempt == 0 {
                            anyhow::bail!("disconnected")
                        }
                        out(&data[60..])
                    });
                }
                initial += 1;
                sink.archive_identity(proofs)?;
                for i in 2..=4 {
                    let data = fs::read(source(&fixture, i, false, "rar"))?;
                    sink.file(Path::new(&format!("archive.part{i}.rar")), |out| out(&data))?;
                }
                Ok(())
            });
        match attempt {
            0 => assert!(prepared.unwrap_err().to_string().contains("disconnected")),
            1 => assert_eq!(issue(&prepared.unwrap_err()), Issue::SourceChanged),
            _ => {
                let done = prepared?;
                assert!(done.archive_recovered());
                record_prepared(&db, id, &done)?;
                let published = publish(&db, id, |_, _| Ok(()))?;
                assert_eq!(
                    fs::read(published.path.join("fixture.bin"))?,
                    fs::read(fixture.join("fixture.bin"))?
                );
            }
        }
        if attempt < 2 {
            assert_eq!(
                fs::read(&source_path)?,
                fs::read(source(&fixture, 2, false, "rar"))?
            );
            assert!(!source_path
                .parent()
                .unwrap()
                .join("archive.part1.rar")
                .exists());
        }
    }
    assert_eq!((initial, supplement), (1, 3));
    Ok(())
}
