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

pub(super) const VERSION: i64 = 3;
fn version(db: &Connection) -> Result<i64> {
    Ok(db.pragma_query_value(None, "user_version", |row| row.get(0))?)
}
fn check_schema(db: &Connection) -> Result<i64> {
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
        for table in ["library", "preferences"] {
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

fn backup(path: &Path, current: i64) -> Result<(String, String)> {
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
