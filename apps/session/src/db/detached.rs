use super::*;
use rusqlite::TransactionBehavior;
use wdeck_storage::RootIdentity;

pub(super) fn install_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS detached_games (
             id TEXT PRIMARY KEY NOT NULL,
             record TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS library_uninstalls (
             id TEXT PRIMARY KEY NOT NULL,
             ticket TEXT NOT NULL UNIQUE,
             record TEXT NOT NULL,
             committed INTEGER NOT NULL DEFAULT 0 CHECK (committed IN (0,1))
         );
         CREATE TABLE IF NOT EXISTS reattached_jobs (
             job TEXT PRIMARY KEY NOT NULL,
             installation TEXT NOT NULL,
             active INTEGER NOT NULL CHECK (active IN (0,1))
         );
         CREATE UNIQUE INDEX IF NOT EXISTS reattached_installation
             ON reattached_jobs(installation) WHERE active=1;
         CREATE TABLE IF NOT EXISTS fresh_managed_imports (id TEXT PRIMARY KEY NOT NULL);
         CREATE TRIGGER IF NOT EXISTS clear_fresh_import_on_change AFTER UPDATE OF record ON library
         WHEN OLD.record IS NOT NEW.record
         BEGIN DELETE FROM fresh_managed_imports WHERE id=OLD.id; END;
         CREATE TRIGGER IF NOT EXISTS clear_fresh_import_on_remove AFTER DELETE ON library
         BEGIN DELETE FROM fresh_managed_imports WHERE id=OLD.id; END;",
    )?;
    Ok(())
}

pub(crate) fn detached(db: &Connection) -> Result<Vec<Record>> {
    let mut stmt = db.prepare("SELECT record FROM detached_games ORDER BY id")?;
    let mut records = Vec::new();
    for record in stmt.query_map([], |r| r.get::<_, String>(0))? {
        records.push(serde_json::from_str(&record?)?);
    }
    Ok(records)
}

pub(crate) fn detached_get(db: &Connection, id: &str) -> Result<Option<Record>> {
    let record: Option<String> = db
        .query_row("SELECT record FROM detached_games WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(record.as_deref().map(serde_json::from_str).transpose()?)
}

/// A reattachment adopts the new import's publication proof. Keep job IDs
/// immutable so old task receipts cannot publish under a different identity.
pub(crate) fn directory_registration(
    db: &Connection,
    id: Uuid,
    origin: &RootIdentity,
) -> Result<bool> {
    let current: Option<(i64, String)> = db
        .query_row(
            "SELECT position,data FROM current_directory_proofs WHERE installation=?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((position, data)) = current {
        let proof: RootIdentity = serde_json::from_str(&data)?;
        return Ok(&proof == origin
            && get(db, &id.to_string())?.is_some_and(|record| {
                record.install.origin.as_ref() == Some(origin)
                    && u64::try_from(position)
                        .is_ok_and(|position| record.install.position_version >= position)
            }));
    }
    let adopted: Option<String> = db
        .query_row(
            "SELECT job FROM reattached_jobs WHERE installation=?1 AND active=1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let job = adopted
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()?
        .unwrap_or(id);
    wdeck_storage::directory_registration(db, job, origin)
}

const FRESH: &str = "SELECT f.id FROM fresh_managed_imports f
    WHERE NOT EXISTS(SELECT 1 FROM archive_policy WHERE installation=f.id)
      AND NOT EXISTS(SELECT 1 FROM archive_backup_status WHERE installation=f.id)
      AND NOT EXISTS(SELECT 1 FROM wdeck_layout_owners WHERE owner=f.id)
      AND NOT EXISTS(SELECT 1 FROM wdeck_layout_choices WHERE owner=f.id)
      AND NOT EXISTS(SELECT 1 FROM library_uninstalls WHERE id=f.id)";

pub(crate) fn fresh_imports(db: &Connection) -> Result<HashSet<Uuid>> {
    let mut sql = db.prepare_cached(FRESH)?;
    let rows = sql.query_map([], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(Uuid::parse_str(&row?)?)).collect()
}

/// The replacement must have no user state to abandon when its UUID retires.
/// The caller also checks the prefix, archive directories and running tasks.
pub(crate) fn pristine(db: &Connection, record: &Record) -> Result<bool> {
    let install = &record.install;
    let Some(origin) = &install.origin else {
        return Ok(false);
    };
    if record.steam.is_some()
        || record.hidden
        || !record.available
        || !install.managed_location()
        || !origin.supports_relocation()
        || !install
            .managed
            .as_ref()
            .is_some_and(|m| m.origin.supports_relocation())
        || install.position_version != 0
        || record.favorite
        || record.last_played != 0
        || record.title_override
        || record.art_overrides != 0
        || record.options != Options::default()
        || install.relative_entry().is_err()
    {
        return Ok(false);
    }
    let unconfigured: bool = db.query_row(
        &format!("SELECT EXISTS({FRESH} AND f.id=?1)"),
        [record.id()],
        |r| r.get(0),
    )?;
    Ok(unconfigured && wdeck_storage::directory_registration(db, install.id, origin)?)
}

pub(crate) fn reattach(
    db: &Connection,
    detached: &Record,
    replacement: &Record,
    recheck: impl FnOnce() -> Result<()>,
) -> Result<Record> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let id = detached.id();
    let job = replacement.id();
    ensure!(
        id != job
            && detached.steam.is_none()
            && detached.install.managed_location()
            && detached.install.runner == replacement.install.runner
            && detached_get(&tx, &id)?.as_ref() == Some(detached)
            && get(&tx, &id)?.is_none()
            && get(&tx, &job)?.as_ref() == Some(replacement)
            && pristine(&tx, replacement)?,
        "重关联目标已变化，请重新选择安装"
    );
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM library_uninstalls WHERE id=?1)",
        [&id],
        |row| row.get(0),
    )?;
    ensure!(!pending, "原卸载事务正在恢复，请稍后重试");
    verify_exclusive(&tx, replacement)?;

    let mut restored = detached.clone();
    let install = &mut restored.install;
    let next = &replacement.install;
    install.root.clone_from(&next.root);
    install.entry = next.relative_entry()?.to_owned();
    install.origin.clone_from(&next.origin);
    install.managed.clone_from(&next.managed);
    install.category.clone_from(&next.category);
    install.position_version = install
        .position_version
        .checked_add(1)
        .context("位置版本已失效")?;
    restored.available = true;

    tx.execute(
        "DELETE FROM current_directory_proofs WHERE installation=?1 OR installation=?2",
        params![id, job],
    )?;
    tx.execute("DELETE FROM library WHERE id=?1", [&job])?;
    tx.execute("DELETE FROM detached_games WHERE id=?1", [&id])?;
    tx.execute(
        "UPDATE reattached_jobs SET active=0 WHERE installation=?1 AND active=1",
        [&id],
    )?;
    tx.execute(
        "INSERT INTO reattached_jobs(job,installation,active) VALUES(?1,?2,1)",
        params![job, id],
    )?;
    save(&tx, &restored)?;
    wdeck_archive_ui::revoke_uninstall_review(&tx, detached.install.id)?;
    recheck()?;
    tx.commit()?;
    Ok(restored)
}

pub(crate) fn verify_exclusive(db: &Connection, record: &Record) -> Result<()> {
    let install = &record.install;
    for other in list(db)?.into_iter().filter(|r| r.install.id != install.id) {
        ensure!(
            !wdeck_storage::lexical_overlap(&other.install.root, &install.root)
                && (install.origin.is_none() || install.origin != other.install.origin),
            "另一项安装占用了这个目录"
        );
    }
    Ok(())
}
