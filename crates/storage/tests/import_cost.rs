//! Run the large case alone on the target filesystem. rchar includes cached
//! reads, SQLite and /proc, so compare orders of magnitude, not exact counts.
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};
use wdeck_storage::*;

fn reads() -> u64 {
    fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|v| {
            v.lines()
                .find_map(|line| line.strip_prefix("rchar: ")?.parse().ok())
        })
        .unwrap_or_default()
}

fn sample(files: usize, chunks: usize) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("library");
    fs::create_dir(&root)?;
    let db = rusqlite::Connection::open_in_memory()?;
    install_schema(&db)?;
    let id = uuid::Uuid::new_v4();
    let source = download::input_path(&root, id, ImportMode::Copy, true, "game")?;
    let plan = ImportPlan {
        source,
        library_root: root.clone(),
        destination: Some("OTHER/Installed".into()),
        mode: ImportMode::Copy,
    };
    let job = create_prepared_idempotent(
        &db,
        id,
        prepare_job_creation_with_source_kind(plan, None, Some(SourceKind::Directory))?,
    )?;
    let buf = vec![42; 262144];
    let events = Arc::new(Mutex::new(Vec::new()));
    let received = events.clone();
    let progress: ProgressSink = Arc::new(move |p| received.lock().unwrap().push(p));
    let cancel = Cancellation::default().with_progress(Some(progress.clone()));
    let start = Instant::now();
    let mut flushed = start;
    let mut received_reads = 0;
    let prepared = download::prepare(&job, &WorkOptions::default(), &cancel, &[], |sink| {
        for i in 0..files {
            sink.file(Path::new(&format!("{i}.exe")), |write| {
                for _ in 0..chunks {
                    write(&buf)?;
                }
                Ok(())
            })?;
        }
        flushed = Instant::now();
        received_reads = reads();
        Ok(())
    })?;
    let job = record_prepared(&db, id, &prepared)?;
    let saved = Instant::now();
    let staged_reads = reads();
    let verified = verify_for_publish(&job, &cancel)?;
    let size = (files * chunks * buf.len()) as u64;
    let events = events.lock().unwrap();
    assert!(events
        .iter()
        .any(|p| p.phase == WorkPhase::Verify && p.bytes == size && p.entries == files));
    if size > 4 * 1024 * 1024 {
        assert!(events.iter().any(|p| p.bytes > 0 && p.bytes < size));
    }
    drop(events);
    let authorized = begin_operation(&db, prepare_publication(&job, verified, &cancel)?)?;
    let verified = Instant::now();
    let verified_reads = reads();
    let report = execute_operation_with_progress(authorized, || Ok(()), Some(progress));
    let published = Instant::now();
    let final_reads = reads();
    assert!(matches!(
        finish_operation(&db, &report, |_, _| Ok(()))?,
        OperationOutcome::Published(_)
    ));
    assert_eq!(fs::read_dir(root.join("OTHER/Installed"))?.count(), files);
    eprintln!("bytes={size} write={:?} seal={:?} verify={:?} publish={:?} seal_reads={} verify_reads={} publish_reads={}",flushed-start,saved-flushed,verified-saved,published-verified,staged_reads.saturating_sub(received_reads), verified_reads.saturating_sub(staged_reads), final_reads.saturating_sub(verified_reads));
    Ok(())
}

#[test]
fn verification_reports_intermediate_and_complete_progress() -> Result<()> {
    sample(2, 12)
}

#[test]
#[ignore = "writes 4 GiB to a disposable library on the target filesystem"]
fn measure_import_cost() -> Result<()> {
    sample(128, 128)
}
