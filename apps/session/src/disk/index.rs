use anyhow::Result;
use crossbeam_channel::{SendTimeoutError, Sender};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wdeck_storage::usage::{Catalog, Root, ScanBudget, VolumeScan};

pub(crate) use wdeck_storage::usage::Volume;

pub(super) const MAX_RESOURCES: usize = 2048;
const CACHE_LIMIT: i64 = MAX_RESOURCES as i64 * 2;
const FRESH_SECONDS: i64 = 20 * 60;
const KEEP_SECONDS: i64 = 7 * 24 * 60 * 60;
const REPORT_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct Resource {
    pub key: String,
    pub path: PathBuf,
}

#[derive(Default)]
pub(crate) struct Report {
    pub volumes: Vec<Volume>,
    pub sizes: HashMap<String, (String, u64)>,
    pub finished: bool,
    pub partial: bool,
    cache: Vec<Cached>,
}

impl Report {
    pub(super) fn failed() -> Self {
        Self {
            finished: true,
            partial: true,
            ..Default::default()
        }
    }
}

struct Cached {
    key: String,
    fingerprint: [u8; 32],
    bytes: u64,
    checked: i64,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn ensure_cache(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS disk_usage_cache (
            resource TEXT PRIMARY KEY,
            fingerprint BLOB NOT NULL,
            bytes INTEGER NOT NULL CHECK (bytes >= 0),
            checked INTEGER NOT NULL
        ) WITHOUT ROWID",
    )?;
    Ok(())
}

fn load(db: &Connection) -> Result<HashMap<String, Cached>> {
    ensure_cache(db)?;
    let mut sql = db.prepare_cached(
        "SELECT resource, fingerprint, bytes, checked FROM disk_usage_cache
         WHERE checked BETWEEN ?1 AND ?2 ORDER BY checked DESC LIMIT ?3",
    )?;
    let time = now();
    let rows = sql.query_map(params![time - KEEP_SECONDS, time, CACHE_LIMIT], |row| {
        Ok(Cached {
            key: row.get(0)?,
            fingerprint: row.get(1)?,
            bytes: row.get::<_, i64>(2)?.max(0) as u64,
            checked: row.get(3)?,
        })
    })?;
    rows.map(|row| {
        let row = row?;
        Ok((row.key.clone(), row))
    })
    .collect()
}

pub(crate) fn accept(db: &Connection, report: &Report) -> Result<()> {
    if report.cache.is_empty() {
        return Ok(());
    }
    let tx = db.unchecked_transaction()?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT INTO disk_usage_cache(resource, fingerprint, bytes, checked)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(resource) DO UPDATE SET fingerprint = excluded.fingerprint,
                   bytes = excluded.bytes, checked = excluded.checked",
        )?;
        for entry in &report.cache {
            insert.execute(params![
                entry.key,
                entry.fingerprint,
                entry.bytes.min(i64::MAX as u64) as i64,
                entry.checked
            ])?;
        }
    }
    tx.execute(
        "DELETE FROM disk_usage_cache WHERE checked < ?1 OR checked > ?2 OR resource IN (
            SELECT resource FROM disk_usage_cache ORDER BY checked DESC, resource LIMIT -1 OFFSET ?3
        )",
        params![now() - KEEP_SECONDS, now(), CACHE_LIMIT],
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn invalidate(db: &Connection, key: &str) -> Result<()> {
    ensure_cache(db)?;
    db.execute("DELETE FROM disk_usage_cache WHERE resource = ?1", [key])?;
    Ok(())
}

struct Request {
    home: PathBuf,
    resources: Vec<Resource>,
    force: bool,
    cache: HashMap<String, Cached>,
    limited: bool,
    tx: Sender<Report>,
    cancel: Arc<AtomicBool>,
}

/// One worker and one replaceable request, even while cancellation is
/// waiting for a filesystem call on a slow device to return.
#[derive(Default)]
pub(super) struct Scanner {
    queue: Option<(Sender<Request>, crossbeam_channel::Receiver<Request>)>,
}

impl Scanner {
    pub(super) fn start(
        &mut self,
        db: &Connection,
        home: &Path,
        mut resources: Vec<Resource>,
        force: bool,
        tx: Sender<Report>,
    ) -> Result<Arc<AtomicBool>> {
        let limited = resources.len() > MAX_RESOURCES;
        resources.truncate(MAX_RESOURCES);
        let cache = load(db)?;
        let home = home.to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        if self.queue.is_none() {
            let (send, waiting) = crossbeam_channel::bounded::<Request>(1);
            let rx = waiting.clone();
            std::thread::Builder::new()
                .name("wdeck-disk-usage".into())
                .spawn(move || {
                    // Linux applies these priorities to this thread. Filesystem
                    // schedulers that do not use I/O priorities can ignore the hint.
                    unsafe {
                        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
                    }
                    for job in rx {
                        if !job.cancel.load(Ordering::Acquire) {
                            run(
                                &job.home,
                                job.resources,
                                job.force,
                                job.cache,
                                job.limited,
                                &job.tx,
                                &job.cancel,
                            );
                        }
                    }
                })?;
            self.queue = Some((send, waiting));
        }
        let (send, waiting) = self.queue.as_ref().unwrap();
        let _ = waiting.try_recv();
        send.try_send(Request {
            home,
            resources,
            force,
            cache,
            limited,
            tx,
            cancel: cancel.clone(),
        })
        .map_err(|_| anyhow::anyhow!("统计任务未能排队"))?;
        Ok(cancel)
    }
}

fn send(tx: &Sender<Report>, mut report: Report, cancel: &AtomicBool) -> bool {
    while !cancel.load(Ordering::Acquire) {
        match tx.send_timeout(report, Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(pending)) => report = pending,
            Err(SendTimeoutError::Disconnected(_)) => break,
        }
    }
    false
}

type RootGroup = Vec<(String, Root)>;

fn fingerprint(volume: &str, roots: &RootGroup, mount_epoch: &[u8; 32]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(mount_epoch);
    hash.update(volume.as_bytes());
    for (name, root) in roots {
        hash.update(name.len().to_le_bytes());
        hash.update(name.as_bytes());
        // The timestamp of an immediate child changes its parent's stamp.
        // Changes deeper in the tree are covered by the cache lifetime.
        hash.update(serde_json::to_vec(&root.stamp).unwrap_or_default());
    }
    hash.finalize().into()
}

fn run(
    home: &Path,
    resources: Vec<Resource>,
    force: bool,
    cache: HashMap<String, Cached>,
    mut partial: bool,
    tx: &Sender<Report>,
    cancel: &AtomicBool,
) {
    let Ok(mut catalog) = Catalog::discover(home) else {
        send(
            tx,
            Report {
                finished: true,
                partial: true,
                ..Report::default()
            },
            cancel,
        );
        return;
    };
    let mut groups: HashMap<String, RootGroup> = HashMap::new();
    let mut keys = HashSet::new();
    for resource in resources {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        if !keys.insert(resource.key.clone()) {
            partial = true;
            continue;
        }
        match catalog.locate(&resource.path) {
            Ok(root) => groups
                .entry(root.volume.clone())
                .or_default()
                .push((resource.key, root)),
            Err(_) => partial = true,
        }
    }
    let mut sizes = HashMap::new();
    let mut pending = Vec::new();
    let time = now();
    let mount_epoch = catalog.mount_epoch();
    for volume in &catalog.volumes {
        let Some(roots) = groups.remove(&volume.key) else {
            continue;
        };
        let fingerprint = fingerprint(&volume.key, &roots, &mount_epoch);
        let mut fresh = true;
        for (name, _) in &roots {
            match cache.get(name).filter(|row| row.fingerprint == fingerprint) {
                Some(row) => {
                    fresh &= row.checked >= time - FRESH_SECONDS;
                    sizes.insert(name.clone(), (volume.key.clone(), row.bytes));
                }
                None => fresh = false,
            }
        }
        if force || !fresh {
            pending.push((volume.key.clone(), fingerprint, roots));
        }
    }
    let finished = pending.is_empty();
    if !send(
        tx,
        Report {
            volumes: catalog.volumes.clone(),
            sizes: sizes.clone(),
            finished,
            partial: partial || !finished,
            ..Report::default()
        },
        cancel,
    ) || finished
    {
        return;
    }
    let mut budget = ScanBudget::new(cancel);
    let mut last_report = Instant::now();
    let mut write = Vec::new();
    for (volume, fingerprint, roots) in pending {
        let mut scan = VolumeScan::new(roots.iter().filter_map(|(_, root)| root.object));
        let mut seen = HashSet::new();
        let mut complete = true;
        let mut group = Vec::with_capacity(roots.len());
        for (key, root) in roots {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let bytes = if root.object.is_some_and(|object| !seen.insert(object)) {
                0
            } else {
                let measured = scan.measure(&catalog, &root, &mut budget);
                complete &= measured.complete;
                measured.bytes
            };
            group.push(Cached {
                key,
                fingerprint,
                bytes,
                checked: time,
            });
            // Publish the new figures together per volume. Mixing new and old
            // roots could temporarily count a hard link twice.
        }
        for entry in &group {
            sizes.insert(entry.key.clone(), (volume.clone(), entry.bytes));
        }
        if complete {
            write.extend(group);
        }
        partial |= !complete;
        if last_report.elapsed() >= REPORT_INTERVAL {
            let _ = tx.try_send(Report {
                volumes: catalog.volumes.clone(),
                sizes: sizes.clone(),
                partial: true,
                ..Report::default()
            });
            last_report = Instant::now();
        }
    }
    send(
        tx,
        Report {
            volumes: catalog.volumes,
            sizes,
            finished: true,
            partial,
            cache: write,
        },
        cancel,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;

    fn start(
        db: &Connection,
        home: &Path,
        resources: Vec<Resource>,
        force: bool,
        tx: Sender<Report>,
    ) -> Result<Arc<AtomicBool>> {
        Scanner::default().start(db, home, resources, force, tx)
    }

    fn roots(paths: &[(&str, &Path)]) -> Vec<Resource> {
        paths
            .iter()
            .map(|(key, path)| Resource {
                key: (*key).to_owned(),
                path: path.to_path_buf(),
            })
            .collect()
    }

    fn next(rx: &crossbeam_channel::Receiver<Report>) -> Report {
        rx.recv_timeout(Duration::from_secs(25)).unwrap()
    }

    #[test]
    fn cached_usage_survives_reopening_and_expiry_starts_remeasurement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("usage.sqlite");
        let game = dir.path().join("game");
        let backup = game.join("backup");
        std::fs::create_dir_all(&backup)?;
        std::fs::write(backup.join("saved"), [1; 4096])?;
        let sources = [("game", game.as_path()), ("backup", backup.as_path())];
        let db = Connection::open(&database)?;
        let (tx, rx) = bounded(4);
        start(&db, dir.path(), roots(&sources), false, tx)?;
        let first = next(&rx);
        assert!(!first.finished);
        assert!(first.sizes.is_empty());
        assert!(!first.volumes.is_empty());
        let result = next(&rx);
        assert!(result.finished && !result.partial);
        assert!(result.sizes.get("backup").unwrap().1 > 0);
        accept(&db, &result)?;
        drop(db);

        let db = Connection::open(&database)?;
        let (tx, rx) = bounded(4);
        start(&db, dir.path(), roots(&sources), false, tx)?;
        let warm = next(&rx);
        assert!(warm.finished && !warm.partial);
        assert_eq!(warm.sizes, result.sizes);
        assert!(warm.cache.is_empty());

        db.execute(
            "UPDATE disk_usage_cache SET checked = ?1",
            [now() - FRESH_SECONDS - 1],
        )?;
        let (tx, rx) = bounded(4);
        start(&db, dir.path(), roots(&sources), false, tx)?;
        let expired = next(&rx);
        assert!(!expired.finished);
        assert_eq!(expired.sizes, result.sizes);
        let refreshed = next(&rx);
        assert!(refreshed.finished && !refreshed.partial);
        accept(&db, &refreshed)?;
        invalidate(&db, "backup")?;

        let (tx, rx) = bounded(4);
        start(&db, dir.path(), roots(&sources), false, tx)?;
        let invalidated = next(&rx);
        assert!(!invalidated.finished);
        assert!(!invalidated.sizes.contains_key("backup"));
        let refreshed = next(&rx);
        assert_eq!(refreshed.sizes, result.sizes);
        Ok(())
    }

    #[test]
    fn cancellation_releases_worker_when_the_report_channel_is_full() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let (tx, rx) = bounded(1);
        let cancel = start(&db, dir.path(), roots(&[("game", dir.path())]), false, tx)?;
        // Keep the initial report in the channel until the worker has seen
        // cancellation. A blocking second send must observe cancellation.
        let deadline = Instant::now() + Duration::from_secs(5);
        while rx.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(rx.len(), 1);
        cancel.store(true, Ordering::Release);
        let mut finished = false;
        while let Ok(report) = rx.recv_timeout(Duration::from_secs(2)) {
            finished |= report.finished;
        }
        // The terminal send may already be inside the timed channel wait,
        // when the consumer resumes it can still deliver one stale report.
        // The actor only applies reports from the active scan.
        assert_eq!(
            rx.try_recv().err(),
            Some(crossbeam_channel::TryRecvError::Disconnected)
        );
        if finished {
            assert!(load(&db)?.is_empty());
        }
        Ok(())
    }

    #[test]
    #[ignore = "run explicitly to measure the empty and warm application caches"]
    fn benchmark_cold_and_warm_application_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let game = dir.path().join("game");
        std::fs::create_dir(&game)?;
        for folder in 0..40 {
            let part = game.join(folder.to_string());
            std::fs::create_dir(&part)?;
            for file in 0..500 {
                std::fs::write(part.join(file.to_string()), [1u8; 4096])?;
            }
        }
        let sources = [("game", game.as_path())];
        let (tx, rx) = bounded(4);
        let before = Instant::now();
        start(&db, dir.path(), roots(&sources), false, tx)?;
        let first = next(&rx);
        let first_display = before.elapsed();
        assert!(!first.finished && first.sizes.is_empty());
        let mut result = next(&rx);
        while !result.finished {
            result = next(&rx);
        }
        let cold = before.elapsed();
        assert!(!result.partial && result.sizes["game"].1 >= 20_000 * 4096);
        accept(&db, &result)?;

        let mut warm = Vec::new();
        for _ in 0..10 {
            let (tx, rx) = bounded(4);
            let before = Instant::now();
            start(&db, dir.path(), roots(&sources), false, tx)?;
            let cached = next(&rx);
            warm.push(before.elapsed());
            assert!(cached.finished && !cached.partial);
            assert_eq!(cached.sizes, result.sizes);
        }
        warm.sort_unstable();
        eprintln!(
            "20,000 4 KiB files (application cache only), first report {first_display:?}, cold {cold:?}, warm median {:?}, warm max {:?}",
            warm[warm.len() / 2],
            warm[warm.len() - 1],
        );
        Ok(())
    }
}
