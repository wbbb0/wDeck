//! Session admits a particular managed installation. SQL manifest decoding,
//! save exclusions, physical identity checks and content verification run on
//! the requesting worker, without a launch or migration lease.
use super::authority::Authority;
use crate::{
    db::{self, Paths, Record},
    Core,
};
use anyhow::{ensure, Context};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use uuid::Uuid;
use wdeck_protocol::Runner;
use wdeck_share::{
    games::{self, Installation, Publication},
    Failure, Result,
};
use wdeck_storage::{Cancellation, EntryKind};

fn installation(record: &Record) -> Option<Installation> {
    let game = &record.install;
    if record.hidden || record.steam.is_some() || !game.managed_location() {
        return None;
    }
    let managed = game.managed.as_ref()?;
    let kind = match game.runner {
        Runner::Proton => EntryKind::WindowsExe,
        Runner::Native => EntryKind::NativeExecutable,
        Runner::Java => EntryKind::JavaJar,
        Runner::Emulated(_) => EntryKind::Nup,
        Runner::Steam => return None,
    };
    Some(Installation {
        id: game.id,
        name: game.name.clone(),
        position: game.position_version,
        root: game.root.clone(),
        origin: game.origin.clone()?,
        library: managed.root.clone(),
        library_origin: managed.origin.clone(),
        entry: game.relative_entry().ok()?.to_owned(),
        kind,
    })
}

fn current<'a>(core: &'a Core, expected: &Installation) -> Result<&'a Record> {
    let record = core
        .games
        .iter()
        .find(|r| r.install.id == expected.id)
        .ok_or(Failure::Expired)?;
    if !record.available || installation(record).as_ref() != Some(expected) {
        return Err(Failure::Expired);
    }
    if core.disk_in_use(record) || core.disk.busy() || core.transfers.busy() || core.sync.busy() {
        return Err(Failure::Busy);
    }
    Ok(record)
}

fn published_job(
    db: &Connection,
    record: &Record,
    expected: &Installation,
) -> anyhow::Result<wdeck_storage::Job> {
    let id = expected.id;
    ensure!(
        db::get(db, &id.to_string())?.as_ref() == Some(record)
            && db::directory_registration(db, id, &expected.origin)?,
        "installation registration changed"
    );
    db::verify_exclusive(db, record)?;
    // Reattachment retains the old installation ID but adopts the new job.
    let adopted: Option<String> = db
        .query_row(
            "SELECT job FROM reattached_jobs WHERE installation=?1 AND active=1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let job_id = adopted
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()?
        .unwrap_or(id);
    let manifest_bytes: i64 = db.query_row(
        "SELECT length(CAST(prepared AS BLOB)) FROM storage_jobs WHERE id=?1",
        [job_id.to_string()],
        |row| row.get(0),
    )?;
    ensure!(
        (1..=96 * 1024 * 1024).contains(&manifest_bytes),
        "manifest size unavailable"
    );
    let job = wdeck_storage::load(db, job_id)?.context("missing publication")?;
    let published = job.published.as_ref().context("missing publication")?;
    if wdeck_storage::current_directory_proof(db, id)?.is_none() {
        ensure!(
            published.origin == expected.origin
                && job.target_root.as_ref() == Some(&expected.library_origin),
            "publication belongs to another installation"
        );
    }
    Ok(job)
}

fn inspect(
    paths: &Paths,
    record: &Record,
    expected: &Installation,
    cancel: &Cancellation,
) -> anyhow::Result<Publication> {
    cancel.check()?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut db = Connection::open_with_flags(paths.data.join("library.sqlite"), flags)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    let tx = db.transaction()?;
    let job = published_job(&tx, record, expected)?;
    drop(tx);
    cancel.check()?;
    ensure!(
        crate::run::owned_game(&record.install),
        "managed root unavailable"
    );
    let file = wdeck_storage::open_installed_entry(
        &expected.root,
        &expected.origin,
        &expected.root.join(&expected.entry),
    )?;
    crate::repair::compatible_entry(&file, &expected.entry, &record.install)?;
    let excluded = wdeck_saves::player::game_exclusions(
        &paths.saves,
        expected.id,
        &record.roots(paths),
        cancel,
    )?;
    Ok(Publication { job, excluded })
}

impl games::Authority for Authority {
    fn installations(&self) -> Result<Vec<Installation>> {
        self.send(|core| Ok(core.games.iter().filter_map(installation).collect()))
    }
    fn publication(&self, install: &Installation, cancel: &Cancellation) -> Result<Publication> {
        let expected = install.clone();
        let (paths, record) =
            self.send(move |core| Ok((core.paths.clone(), current(core, &expected)?.clone())))?;
        let proof = inspect(&paths, &record, install, cancel)
            .map_err(|_| Failure::Conflict("没有可核实的发布记录，或游戏与存档位置已变化"))?;
        self.current(install)?;
        Ok(proof)
    }
    fn current(&self, install: &Installation) -> Result<()> {
        let expected = install.clone();
        self.send(move |core| current(core, &expected).map(|_| ()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    use wdeck_storage::{ImportMode, ImportPlan, RootIdentity, WorkOptions};

    #[test]
    fn active_reattachment_uses_the_adopted_job_and_does_not_create_save_data() -> anyhow::Result<()>
    {
        if !crate::test_process::isolated()? {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let data = home.join("data");
        let saves = data.join("saves");
        let source = home.join("input");
        let library = home.join("Games");
        fs::create_dir_all(&saves)?;
        fs::set_permissions(&saves, fs::Permissions::from_mode(0o700))?;
        fs::create_dir(&source)?;
        fs::create_dir(&library)?;
        fs::write(source.join("play"), b"\x7fELFdata")?;
        fs::set_permissions(source.join("play"), fs::Permissions::from_mode(0o755))?;
        let paths = Paths {
            home: home.into(),
            data: data.clone(),
            saves: saves.clone(),
            prefixes: data.join("prefixes"),
            art: Default::default(),
            runtime: Default::default(),
            bin: Default::default(),
            platform: Default::default(),
        };
        let db = Connection::open(data.join("library.sqlite"))?;
        wdeck_storage::install_schema(&db)?;
        db.execute_batch("CREATE TABLE library(id TEXT PRIMARY KEY, record TEXT NOT NULL);
            CREATE TABLE reattached_jobs(job TEXT PRIMARY KEY, installation TEXT NOT NULL,active INTEGER NOT NULL);")?;
        let cancel = Cancellation::default();
        let plan = ImportPlan {
            source,
            library_root: library.clone(),
            destination: Some("OTHER/Game".into()),
            mode: ImportMode::Copy,
        };
        let job = wdeck_storage::create(&db, &plan)?;
        let prepared = wdeck_storage::prepare(&job, &WorkOptions::default(), &cancel)?;
        wdeck_storage::record_prepared(&db, job.id, &prepared)?;
        let result = wdeck_storage::publish(&db, job.id, |_, _| Ok(()))?;
        let original = Uuid::new_v4();
        let mut record = Record {
            install: serde_json::from_value(json!({
                "id":original,"name":"Game","developer":"Test","entry":"play","root":result.path,
                "runner":"native","art":{},"origin":result.origin,"position_version":1,
                "managed":{"root":library,"origin":RootIdentity::capture(&library)?}
            }))?,
            steam: None,
            options: Default::default(),
            title_override: false,
            art_overrides: 0,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: 1,
            available: true,
        };
        db.execute(
            "INSERT INTO library VALUES(?1,?2)",
            [original.to_string(), serde_json::to_string(&record)?],
        )?;
        db.execute(
            "INSERT INTO reattached_jobs VALUES(?1,?2,1)",
            [job.id.to_string(), original.to_string()],
        )?;
        let expected = installation(&record).unwrap();
        let proof = inspect(&paths, &record, &expected, &cancel)?;
        assert_eq!(proof.job.id, job.id);
        assert!(!saves.join(original.to_string()).exists());
        db.execute("UPDATE reattached_jobs SET active=0", [])?;
        assert!(inspect(&paths, &record, &expected, &cancel).is_err());
        record.steam = Some("owned".into());
        assert!(installation(&record).is_none());
        record.steam = None;
        record.hidden = true;
        assert!(installation(&record).is_none());
        Ok(())
    }
}
