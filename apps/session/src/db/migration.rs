//! Upgrade a real library only after a complete, standalone snapshot is durable.
//! The caller holds the per-user session lock. BEGIN IMMEDIATE also excludes
//! other SQLite writers while a second, read-only connection takes the backup.
use super::*;
use rusqlite::{
    backup::{Backup, StepResult},
    OpenFlags, TransactionBehavior,
};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use wdeck_storage::fs::Dir;

// v8 identifies each source draft by UUID. Older clients can decode
// the same JSON but cannot submit or dismiss these independent drafts.
pub(super) const VERSION: i64 = 8;
fn version(db: &Connection) -> Result<i64> {
    Ok(db.pragma_query_value(None, "user_version", |row| row.get(0))?)
}
pub(super) fn check_schema(db: &Connection) -> Result<i64> {
    let current = version(db)?;
    ensure!(
        (0..=VERSION).contains(&current),
        "database requires a newer wDeck version"
    );
    if current == 0 {
        ensure!(
            !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*')",
                [],
                |r| r.get::<_, bool>(0)
            )?,
            "unversioned library is not empty"
        );
    } else {
        let mut tables = vec!["library", "preferences"];
        if current >= 5 {
            tables.extend([
                "detached_games",
                "library_uninstalls",
                "reattached_jobs",
                "fresh_managed_imports",
            ]);
        }
        if current >= 6 {
            tables.extend([
                "file_actions",
                "library_transfers",
                "current_directory_proofs",
            ]);
        }
        for table in tables {
            ensure!(
                db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
                    [table],
                    |r| r.get::<_, bool>(0)
                )?,
                "incomplete library schema"
            );
        }
    }
    Ok(current)
}

pub(super) fn backup(path: &Path, current: i64) -> Result<(String, String)> {
    let dir_path = path.parent().context("library directory missing")?;
    let dir = Dir::open(dir_path)?;
    dir.check_private()?;
    let source = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    ensure!(
        check_schema(&source)? == current,
        "library changed before backup"
    );
    let id = Uuid::new_v4();
    let staging = format!(".migrate-{id}.sqlite");
    let staged = OsStr::new(&staging);
    let final_name = format!("library-v{current}-{id}.sqlite");
    let file = dir.create_file(staged, 0o600)?;
    let result = (|| -> Result<()> {
        let mut dest = Connection::open_with_flags(
            dir_path.join(staged),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        dest.execute_batch("PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;")?;
        {
            let backup = Backup::new(&source, &mut dest)?;
            ensure!(
                matches!(backup.step(-1)?, StepResult::Done),
                "backup was interrupted"
            );
        }
        let journal: String = dest.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
        ensure!(
            journal == "delete" && check_schema(&dest)? == current,
            "invalid backup version"
        );
        let integrity: String = dest.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(integrity == "ok", "backup integrity check failed");
        dest.close().map_err(|(_, e)| e)?;
        file.sync_all()?;
        ensure!(
            wdeck_storage::fs::Identity::of(&file)?
                == wdeck_storage::fs::Identity::of(&dir.read(staged)?)?,
            "backup file changed"
        );
        dir.rename_noreplace(staged, &dir, OsStr::new(&final_name))?;
        dir.sync()?;
        Ok(())
    })();
    if let Err(e) = result {
        // Do not touch any replacement at the temporary path.
        if let (Ok(expected), Ok(actual)) = (
            wdeck_storage::fs::Identity::of(&file),
            dir.read(staged)
                .and_then(|f| wdeck_storage::fs::Identity::of(&f)),
        ) {
            if expected == actual {
                let _ = dir.unlink(staged, false);
            }
        }
        return Err(e);
    }
    let mut reader = dir.read(OsStr::new(&final_name))?;
    let mut hash = Sha256::new();
    std::io::copy(&mut reader, &mut hash)?;
    Ok((final_name, format!("{:x}", hash.finalize())))
}

/// Upgrade only the registered record and workflow copies of the *same*
/// installation. Historical file jobs and operation evidence remain immutable.
fn upgrade_installations(tx: &Transaction<'_>) -> Result<()> {
    let mut snapshots = std::collections::HashMap::new();
    for mut record in list(tx)? {
        let original = record.install.clone();
        if record.steam.is_none() {
            if let Ok(relative) = original.relative_entry() {
                record.install.entry = relative.to_path_buf();
            }
        } else if record.title_override {
            record.art_overrides = 7;
        }
        // A directory looking like VN/Title does not imply ownership. Old
        // installations have no managed-root proof and stay where they are.
        record.install.managed = None;
        record.install.position_version = 0;
        if let Some(work) = &original.vndb_work {
            record
                .install
                .details
                .sources
                .insert("vndb".into(), work.clone());
        }
        if let Some(release) = &original.vndb_release {
            record
                .install
                .details
                .releases
                .insert("vndb".into(), release.clone());
        }
        wdeck_workflow::makers::save(tx, &record.install.developer, &mut record.install.details)?;
        save(tx, &record)?;
        snapshots.insert(original.id, (original, record.install));
    }
    if !tx.table_exists(None, "workflow_tasks")? {
        return Ok(());
    }
    let mut q = tx.prepare("SELECT task_key,data FROM workflow_tasks")?;
    let rows = q
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(q);
    for (key, data) in rows {
        let mut task: serde_json::Value = serde_json::from_str(&data)?;
        if task["existing"].is_object() && !task["relocation"].is_object() {
            tx.execute("DELETE FROM workflow_tasks WHERE task_key=?1", [key])?;
            continue;
        }
        if task["relocation"].is_object() {
            let snapshot: Installation = serde_json::from_value(task["relocation"].clone())?;
            if let Some((old, new)) = snapshots
                .get(&snapshot.id)
                .filter(|(old, _)| old == &snapshot)
            {
                task["relocation"] = serde_json::to_value(new)?;
                task["category"] = old.category.clone().into();
                task["details"] = serde_json::to_value(&new.details)?;
            }
        }
        // Never resume a pre-upgrade metadata selection without confirmation.
        // A publication with durable evidence must still retain its final IDs.
        let approved = matches!(
            task["step"].as_str(),
            Some("Publishing" | "Done" | "Review" | "Trashing" | "TrashConfirm")
        );
        if approved {
            for (field, group) in [("work", "sources"), ("release", "releases")] {
                if let Some(id) = task[field]["id"].as_str().map(str::to_owned) {
                    task["details"][group]["vndb"] = id.into();
                }
            }
        } else if !task["relocation"].is_object() && task["step"].is_string() {
            if let Some(source) = task["source"].as_str().map(Path::new) {
                let name = if task["source_directory"] == true {
                    source.file_name()
                } else {
                    source.file_stem()
                };
                task["name"] = name
                    .and_then(OsStr::to_str)
                    .unwrap_or_default()
                    .to_owned()
                    .into();
            }
            task["details"] = serde_json::json!({});
            task["art"] = serde_json::json!({});
            task["maker"] = "".into();
            if matches!(
                task["step"].as_str(),
                Some("Artwork" | "Confirm" | "MoveConfirm")
            ) {
                task["step"] = "Metadata".into();
            }
        }
        if let Some(object) = task.as_object_mut() {
            for field in [
                "query",
                "work",
                "release",
                "works",
                "releases",
                "metadata_undo",
                "recent_queries",
                "preview",
                "reveal",
            ] {
                object.remove(field);
            }
        }
        tx.execute(
            "UPDATE workflow_tasks SET data=?1 WHERE task_key=?2",
            params![task.to_string(), key],
        )?;
    }
    Ok(())
}

pub(super) fn configure(db: &Connection) -> Result<()> {
    let version = check_schema(db)?;
    db.busy_timeout(std::time::Duration::from_millis(300))?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
        PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;",
    )?;
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    ensure!(
        check_schema(&tx)? == version,
        "library changed during migration"
    );
    let copy = if version > 0 && version < VERSION {
        let file = db
            .path()
            .filter(|path| !path.is_empty())
            .context("upgrade requires a file-backed database")?;
        Some(backup(Path::new(file), version).context("pre-upgrade backup failed")?)
    } else {
        None
    };
    tx.execute_batch("CREATE TABLE IF NOT EXISTS library(
        id TEXT PRIMARY KEY NOT NULL,
        steam TEXT UNIQUE,
        record TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS preferences (name TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS library_upgrades (
            previous INTEGER NOT NULL PRIMARY KEY,
            backup TEXT NOT NULL UNIQUE,
            sha256 TEXT NOT NULL
        );")?;
    if let Some((name, digest)) = copy {
        tx.execute(
            "INSERT INTO library_upgrades(previous,backup,sha256) VALUES(?1,?2,?3)",
            params![version, name, digest],
        )?;
    }
    wdeck_storage::install_schema(&tx)?;
    wdeck_workflow::makers::init(&tx)?;
    detached::install_schema(&tx)?;
    crate::file_tasks::install_schema(&tx)?;
    tx.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS remove_current_directory_proof AFTER DELETE ON library
        BEGIN DELETE FROM current_directory_proofs WHERE installation=OLD.id; END;",
    )?;
    if (1..4).contains(&version) {
        upgrade_installations(&tx)?;
    }
    if version != VERSION {
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    tx.commit()?;
    wdeck_layouts::install_schema(db)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(file: &Path) -> Result<Connection> {
        let db = Connection::open(file)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE library(id TEXT PRIMARY KEY,steam TEXT UNIQUE, record TEXT NOT NULL);
            CREATE TABLE preferences(name TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE workflow_tasks(task_key TEXT PRIMARY KEY,data TEXT);
            PRAGMA user_version=1;
            PRAGMA wal_checkpoint(TRUNCATE);
            INSERT INTO workflow_tasks VALUES ('import:draft','{}');
            INSERT INTO preferences VALUES ('probe','only-in-wal');",
        )?;
        Ok(db)
    }

    #[test]
    fn v3_entries_and_relocation_snapshots_change_together_without_moving_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        private(tmp.path())?;
        let db = legacy(&tmp.path().join("library.sqlite"))?;
        db.pragma_update(None, "user_version", 3)?;
        let id = Uuid::new_v4();
        let root = tmp.path().join("ADV/制作组/游戏");
        let entry = root.join("bin/game.exe");
        fs::create_dir_all(entry.parent().unwrap())?;
        fs::write(&entry, b"executable")?;
        let old = serde_json::json!({
            "id":id, "name":"游戏","developer":"Maker","root":root,"entry":entry,
            "runner":"proton","art":{},"vndb_work":"v7","vndb_release":"r91"
        });
        let record = serde_json::json!({"install":old,"added":7,"available":true,"favorite":true});
        db.execute(
            "INSERT INTO library VALUES(?1,NULL,?2)",
            params![id.to_string(), record.to_string()],
        )?;
        let task = serde_json::json!({"relocation":old,"query":"sensitive","work":{"id":"v7","title":"payload"}});
        db.execute(
            "INSERT INTO workflow_tasks VALUES('relocation',?1)",
            [task.to_string()],
        )?;
        db.execute(
            "INSERT INTO workflow_tasks VALUES('edit',?1)",
            [serde_json::json!({"existing":old}).to_string()],
        )?;
        for step in ["Confirm", "Publishing"] {
            let pending = serde_json::json!({"step":step,"work":{"id":"v8","title":"payload"},"release":{"id":"r9"},
                "source":"/tmp/Source","source_directory":true, "query":"secret","name":"payload","maker":"Maker","art":{"cover":"cover"}});
            db.execute(
                "INSERT INTO workflow_tasks VALUES(?1,?2)",
                params![step, pending.to_string()],
            )?;
        }
        configure(&db)?;
        let read = |step: &str| -> Result<serde_json::Value> {
            let data: String = db.query_row(
                "SELECT data FROM workflow_tasks WHERE task_key=?1",
                [step],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&data)?)
        };
        let pending = read("Confirm")?;
        assert_eq!(pending["step"], "Metadata");
        assert_eq!(pending["name"], "Source");
        assert_eq!(pending["maker"], "");
        assert!(
            pending["work"].is_null()
                && pending["query"].is_null()
                && pending["details"]["sources"].is_null()
        );
        let approved = read("Publishing")?;
        assert_eq!(approved["details"]["sources"]["vndb"], "v8");
        assert_eq!(approved["details"]["releases"]["vndb"], "r9");
        assert!(approved["work"].is_null() && approved["query"].is_null());
        let current = get(&db, &id.to_string())?.unwrap();
        assert_eq!(current.install.entry, Path::new("bin/game.exe"));
        assert_eq!(current.install.root, root);
        assert!(current.install.managed.is_none());
        assert_eq!(current.install.details.makers.len(), 1);
        assert_eq!(current.install.details.releases["vndb"], "r91");
        assert!(current.favorite && entry.is_file());
        let snapshot: String = db.query_row(
            "SELECT data FROM workflow_tasks WHERE task_key='relocation'",
            [],
            |r| r.get(0),
        )?;
        assert!(!snapshot.contains("payload") && !snapshot.contains("sensitive"));
        let value: serde_json::Value = serde_json::from_str(&snapshot)?;
        let restored: Installation = serde_json::from_value(value["relocation"].clone())?;
        assert_eq!(restored, current.install);
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM workflow_tasks WHERE task_key='edit'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        let backup: String = db.query_row(
            "SELECT backup FROM library_upgrades WHERE previous=3",
            [],
            |r| r.get(0),
        )?;
        let original = Connection::open(tmp.path().join(backup))?;
        assert_eq!(
            get(&original, &id.to_string())?.unwrap().install.entry,
            entry
        );
        assert_eq!(version(&original)?, 3);
        Ok(())
    }

    #[test]
    fn version_two_has_its_own_verified_snapshot() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        private(tmp.path())?;
        let path = tmp.path().join("library.sqlite");
        let db = legacy(&path)?;
        db.pragma_update(None, "user_version", 2)?;
        configure(&db)?;
        let file: String = db.query_row(
            "SELECT backup FROM library_upgrades WHERE previous=2",
            [],
            |row| row.get(0),
        )?;
        let copy = Connection::open(tmp.path().join(file))?;
        assert_eq!(version(&copy)?, 2);
        assert_eq!(version(&db)?, VERSION);
        Ok(())
    }

    #[test]
    fn v4_backup_keeps_installation_evidence_and_no_import_is_marked_fresh() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        private(tmp.path())?;
        let db = legacy(&tmp.path().join("library.sqlite"))?;
        let library = tmp.path().join("Games");
        let root = library.join("VN/Fixture");
        fs::create_dir_all(root.join("bin"))?;
        fs::write(root.join("bin/play.exe"), b"fixture")?;
        let id = Uuid::new_v4().to_string();
        let original: Record = serde_json::from_value(serde_json::json!({
            "install": {
                "id": id,
                "name": "Fixture",
                "developer": "Fixture Developer",
                "root": root,
                "entry": "bin/play.exe",
                "runner": "proton",
                "art": {},
                "category": "VN",
                "origin": wdeck_storage::RootIdentity::capture(&root)?,
                "managed": {"root": library, "origin": wdeck_storage::RootIdentity::capture(&library)?},
                "position_version": 6,
            },
            "available":true, "added":100, "favorite":true,
        }))?;
        db.pragma_update(None, "user_version", 4)?;
        db.execute(
            "INSERT INTO library VALUES(?1,NULL,?2)",
            params![id, serde_json::to_string(&original)?],
        )?;

        configure(&db)?;
        assert_eq!(version(&db)?, VERSION);
        assert_eq!(get(&db, &id)?.as_ref(), Some(&original));
        assert!(!pristine(&db, &original)?);
        let fresh: i64 = db.query_row("SELECT COUNT(*) FROM fresh_managed_imports", [], |r| {
            r.get(0)
        })?;
        assert_eq!(fresh, 0);
        let (filename, digest): (String, String) = db.query_row(
            "SELECT backup,sha256 FROM library_upgrades WHERE previous=4",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let backup = tmp.path().join(filename);
        assert_eq!(format!("{:x}", Sha256::digest(fs::read(&backup)?)), digest);
        let old = Connection::open_with_flags(&backup, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(version(&old)?, 4);
        assert_eq!(get(&old, &id)?.as_ref(), Some(&original));
        assert!(!old.table_exists(None, "library_uninstalls")?);
        assert_eq!(fs::read(root.join("bin/play.exe"))?, b"fixture");
        Ok(())
    }

    #[test]
    fn direct_upgrade_retains_the_exact_old_records_and_a_reopenable_snapshot() -> Result<()> {
        for previous in [5, 6] {
            verify_direct_upgrade(previous)?;
        }
        Ok(())
    }

    fn verify_direct_upgrade(previous: i64) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        private(tmp.path())?;
        let db = Connection::open(tmp.path().join("library.sqlite"))?;
        configure(&db)?;
        let added_in_six = [
            "file_actions",
            "library_transfers",
            "current_directory_proofs",
        ];
        if previous == 5 {
            db.execute_batch(
                "DROP TRIGGER remove_current_directory_proof;
                 DROP TABLE file_actions;
                 DROP TABLE library_transfers;
                 DROP TABLE current_directory_proofs;",
            )?;
        }
        db.pragma_update(None, "user_version", previous)?;
        let old = serde_json::json!({
            "install": {
                "id": Uuid::new_v4(), "name": "A game", "developer": "A studio",
                "root": "/library/demo", "entry": "demo.exe", "runner": "proton", "art": {}
            },
            "available": true, "added": 11
        })
        .to_string();
        db.execute("INSERT INTO library VALUES ('legacy',NULL,?1)", [&old])?;
        db.execute(
            "INSERT INTO detached_games (id,record) VALUES ('old',?1)",
            [&old],
        )?;
        configure(&db)?;
        assert_eq!(version(&db)?, VERSION);
        let file: String = db.query_row(
            "SELECT backup FROM library_upgrades WHERE previous=?1",
            [previous],
            |row| row.get(0),
        )?;
        let backup =
            Connection::open_with_flags(tmp.path().join(file), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(version(&backup)?, previous);
        for table in added_in_six {
            assert_eq!(backup.table_exists(None, table)?, previous >= 6);
            assert!(db.table_exists(None, table)?);
        }
        configure(&db)?;
        let sources: i64 = db.query_row("SELECT count(*) FROM library_upgrades", [], |row| {
            row.get(0)
        })?;
        assert_eq!(sources, 1);
        for source in [&db, &backup] {
            assert_eq!(
                source.query_row("SELECT record FROM library WHERE id='legacy'", [], |r| {
                    r.get::<_, String>(0)
                })?,
                old
            );
            assert_eq!(get(source, "legacy")?.unwrap().install.native_id, None);
            assert_eq!(
                detached_get(source, "old")?.unwrap().install.runner,
                Runner::Proton
            );
        }
        Ok(())
    }

    #[test]
    fn upgrade_preserves_uncheckpointed_data_and_snapshot_is_standalone() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        private(tmp.path())?;
        let path = tmp.path().join("library.sqlite");
        let writer = legacy(&path)?;
        assert!(tmp.path().join("library.sqlite-wal").metadata()?.len() > 0);
        let second = Connection::open(&path)?;
        configure(&second)?;
        assert_eq!(version(&writer)?, VERSION);
        let name: String = writer.query_row(
            "SELECT backup FROM library_upgrades WHERE previous=1",
            [],
            |r| r.get(0),
        )?;
        assert!(name.starts_with("library-v1-") && !name.contains('/'));
        let copy_path = tmp.path().join(&name);
        let copy = Connection::open_with_flags(&copy_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(version(&copy)?, 1);
        assert_eq!(
            copy.query_row(
                "SELECT value FROM preferences WHERE name='probe'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "only-in-wal"
        );
        assert_eq!(
            copy.query_row("SELECT count(*) FROM workflow_tasks", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        writer.execute("DELETE FROM preferences WHERE name='probe'", [])?;
        assert_eq!(
            copy.query_row("SELECT count(*) FROM preferences", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        configure(&second)?;
        assert_eq!(
            name,
            second.query_row("SELECT backup FROM library_upgrades", [], |r| r
                .get::<_, String>(0))?
        );
        assert_eq!(
            fs::read_dir(tmp.path())?
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("library-v1-"))
                .count(),
            1
        );
        Ok(())
    }
    #[test]
    fn unsafe_backup_directory_and_unknown_schema_refuse_migration() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("library.sqlite");
        let db = legacy(&path)?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o750))?;
        assert!(configure(&db).is_err());
        assert_eq!(version(&db)?, 1);
        assert_eq!(
            db.query_row("SELECT count(*) FROM preferences", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        let unknown = Connection::open_in_memory()?;
        unknown.execute_batch("CREATE TABLE unknown(id INTEGER);")?;
        assert!(configure(&unknown).is_err());
        assert_eq!(version(&unknown)?, 0);
        let lookalike = Connection::open_in_memory()?;
        lookalike.execute_batch("CREATE TABLE sqliteX(x);")?;
        assert!(configure(&lookalike).is_err());
        assert_eq!(version(&lookalike)?, 0);
        Ok(())
    }
    #[test]
    fn failed_ddl_rolls_back_version_and_retry_does_not_overwrite_the_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        private(tmp.path())?;
        let path = tmp.path().join("library.sqlite");
        let db = legacy(&path)?;
        db.execute_batch("CREATE VIEW library_upgrades AS SELECT name FROM preferences")?;
        assert!(configure(&db).is_err());
        assert_eq!(version(&db)?, 1);
        db.execute_batch("DROP VIEW library_upgrades")?;
        configure(&db)?;
        assert_eq!(version(&db)?, VERSION);
        assert_eq!(
            fs::read_dir(tmp.path())?
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("library-v1-"))
                .count(),
            2
        );
        Ok(())
    }
}
