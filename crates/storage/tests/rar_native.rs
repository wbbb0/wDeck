//! Real Bubblewrap and libunrar with synthetic inputs.

use anyhow::Result;
use rusqlite::Connection;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wdeck_storage::*;

fn path(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("missing fixture variable {name}"))
        .into()
}

#[test]
#[ignore = "requires native UnRAR and Bubblewrap in the test environment"]
fn sandbox_reports_synced_entry_and_seals_the_same_file() -> Result<()> {
    use std::io::Read;
    // Synthetic RAR 4 store records: bin/game.EXE = ready, notes.txt = ignored.
    let archive = b"Rar!\x1a\x07\0\xcf\x90s\0\0\r\0\0\0\0\0\0\0\
        \xe7\xc0t\0\x80,\0\x05\0\0\0\x05\0\0\0\x03\xaf\x85\x95(\0\0\0\0\
        \x140\x0c\0\xa4\x81\0\0bin/game.EXEready\
        \x81$t\0\x80)\0\x07\0\0\0\x07\0\0\0\x03NA\xd4\xd6\0\0\0\0\
        \x140\t\0\xa4\x81\0\0notes.txtignored\xc4={\0@\x07\0";
    let tmp = tempfile::tempdir()?;
    let library = tmp.path().join("library");
    fs::create_dir(&library)?;
    let source = tmp.path().join("fixture.rar");
    fs::write(&source, archive)?;
    let db = Connection::open_in_memory()?;
    install_schema(&db)?;
    let job = create(
        &db,
        &ImportPlan {
            source,
            library_root: library.clone(),
            destination: None,
            mode: ImportMode::ExtractRar,
        },
    )?;
    let (send, receive) = std::sync::mpsc::channel();
    let options = WorkOptions {
        rar: Some(RarBackend {
            bubblewrap: path("WD_TEST_BWRAP"),
            library: path("WD_TEST_LIBUNRAR"),
            worker: env!("CARGO_BIN_EXE_wdeck-rar-worker").into(),
        }),
        on_entry: Some(Arc::new(move |entry| send.send(entry).unwrap())),
        ..Default::default()
    };
    let prepared = prepare(&job, &options, &Cancellation::default())?;
    let preview = receive.try_recv()?;
    assert_eq!(preview.candidate.path, Path::new("bin/game.EXE"));
    assert_eq!(preview.candidate.kind, EntryKind::WindowsExe);
    assert!(preview.matches_archive(&prepared));
    let mut text = String::new();
    preview.open()?.read_to_string(&mut text)?;
    assert_eq!(text, "ready");
    assert!(receive.try_recv().is_err());

    // A sealed network transfer must expose the extracted game, never its input.
    let id = JobId::new_v4();
    let mode = ImportMode::ExtractRar;
    let source = download::input_path(&library, id, mode, false, "sample.rar")?;
    let name = source.file_name().unwrap().to_owned();
    let online = create_prepared_idempotent(
        &db,
        id,
        prepare_job_creation_with_source_kind(
            ImportPlan {
                source,
                library_root: library,
                destination: None,
                mode,
            },
            None,
            Some(SourceKind::File),
        )?,
    )?;
    let sealed = download::prepare(&online, &options, &Cancellation::default(), &[], |sink| {
        sink.file(Path::new(&name), |write| write(archive))
    })?;
    let entry = receive.try_recv()?;
    assert_eq!(entry.candidate, preview.candidate);
    assert!(entry.matches_archive(&sealed));
    assert!(!preview.matches_archive(&sealed));
    assert!(receive.try_recv().is_err());

    for (job, prepared, early, folder) in [
        (job, prepared, preview, "local"),
        (online, sealed, entry, "download"),
    ] {
        record_prepared(&db, job.id, &prepared)?;
        let destination = game_destination("OTHER", folder)?;
        let job = set_destination(&db, job.id, &destination)?;
        let verified = verify_for_publish(&job, &Cancellation::default())?;
        let game = if folder == "local" {
            assert!(publish_verified(&db, job.id, verified, |_, _| {
                anyhow::bail!("interrupted after extraction and rename")
            })
            .is_err());
            let Recovery::Published(game) = recover(&db, job.id, |_, _| Ok(()))? else {
                anyhow::bail!("expected a recovered extraction");
            };
            game
        } else {
            publish_verified(&db, job.id, verified, |_, _| Ok(()))?
        };
        assert_eq!(game.path, job.plan.library_root.join(destination));
        assert_eq!(fs::read(game.path.join(&early.candidate.path))?, b"ready");
        assert_eq!(fs::read(game.path.join("notes.txt"))?, b"ignored");
    }
    Ok(())
}

#[test]
#[ignore = "requires native UnRAR and Bubblewrap in the test environment"]
fn encrypted_split_native_worker() -> Result<()> {
    let fixture = path("WD_TEST_RAR_FIXTURE");
    let temporary = tempfile::tempdir()?;
    let archives = temporary.path().join("Downloads");
    let library = temporary.path().join("library");
    fs::create_dir(&archives)?;
    fs::create_dir(&library)?;
    let mut volume_names = Vec::new();
    for entry in fs::read_dir(&fixture)? {
        let entry = entry?;
        if entry
            .path()
            .extension()
            .is_some_and(|suffix| suffix == "rar")
        {
            let name = entry.file_name();
            fs::copy(entry.path(), archives.join(&name))?;
            fs::set_permissions(archives.join(&name), fs::Permissions::from_mode(0o600))?;
            volume_names.push(name);
        }
    }
    volume_names.sort();
    assert_eq!(volume_names.len(), 4);
    let roots = MoveRoots::new(vec![archives.clone()])?;
    // A valid but unrelated archive with the next sequential name was
    // cached. The decoder never consumes it, so it must not be authorized.
    let extra = archives.join("bundle.part5.rar");
    fs::copy(archives.join(&volume_names[0]), &extra)?;
    let db = Connection::open_in_memory()?;
    install_schema(&db)?;
    let job = create(
        &db,
        &ImportPlan {
            source: archives.join(&volume_names[1]),
            library_root: library,
            destination: Some(PathBuf::from("OTHER/Game")),
            mode: ImportMode::ExtractRar,
        },
    )?;
    let mut options = WorkOptions {
        rar: Some(RarBackend {
            bubblewrap: path("WD_TEST_BWRAP"),
            library: path("WD_TEST_LIBUNRAR"),
            worker: PathBuf::from(env!("CARGO_BIN_EXE_wdeck-rar-worker")),
        }),
        ..WorkOptions::default()
    };
    let cancel = Cancellation::default();
    assert_eq!(
        issue(&prepare(&job, &options, &cancel).unwrap_err()),
        Issue::NeedPassword
    );
    options.password = Some(Arc::new(SessionPassword::new(
        "wrong-fixture-password".into(),
    )?));
    assert_eq!(
        issue(&prepare(&job, &options, &cancel).unwrap_err()),
        Issue::BadPassword
    );
    options.password = Some(Arc::new(SessionPassword::new(
        "synthetic-wdeck-fixture".into(),
    )?));
    let prepared = prepare(&job, &options, &cancel)?;
    assert_eq!(prepared.bytes, 930_000);
    record_prepared(&db, job.id, &prepared)?;
    let game = publish(&db, job.id, |_, _| Ok(()))?;
    let published = load(&db, job.id)?.unwrap();
    assert_eq!(
        cleanup_sources(&published, &roots),
        volume_names
            .iter()
            .map(|name| archives.join(name))
            .collect::<Vec<_>>()
    );
    let retirement = prepare_retirement(
        &published,
        &cancel,
        std::slice::from_ref(&game.path),
        &roots,
    )?;
    let committed = begin_operation(&db, retirement)?;
    let result = execute_operation(committed, || Ok(()));
    let OperationOutcome::Retired(output) = finish_operation(&db, &result, |_, _| {
        panic!("retirement must not register the installation again")
    })?
    else {
        anyhow::bail!("retirement requires review: {:?}", result.issue());
    };
    assert!(pending_operations(&db)?.is_empty());
    assert!(extra.is_file());
    assert_eq!(fs::read_dir(output)?.count(), 4);
    for name in &volume_names {
        assert!(!archives.join(name).exists());
        fs::copy(fixture.join(name), archives.join(name))?;
    }
    fs::remove_file(&extra)?;
    for file in ["fixture.bin", "日本語/セーブ.txt"] {
        assert_eq!(
            fs::read(game.path.join(file))?,
            fs::read(fixture.join(file))?
        );
    }
    let lost = archives.join(&volume_names[3]);
    fs::rename(&lost, temporary.path().join("missing-volume"))?;
    let other_job = create(
        &db,
        &ImportPlan {
            destination: Some(PathBuf::from("OTHER/OtherGame")),
            ..job.plan
        },
    )?;
    assert_eq!(
        issue(&prepare(&other_job, &options, &cancel).unwrap_err()),
        Issue::MissingVolume
    );
    assert_eq!(load(&db, other_job.id)?.unwrap().state, JobState::Pending);
    assert!(Path::new(&game.path).exists());
    Ok(())
}
