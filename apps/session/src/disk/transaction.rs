//! The session writes SQLite; a worker performs each filesystem step.
use crate::db::{self, Record};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use uuid::Uuid;
use wdeck_storage::uninstall::{Target, Verified};

#[derive(Clone, Debug)]
pub(crate) struct Uninstall {
    pub(crate) record: Record,
    ticket: Uuid,
}

pub(crate) struct Isolated(Uuid);

impl Uninstall {
    pub(crate) fn new(record: &Record) -> Result<Self> {
        ensure!(
            !record.install.id.is_nil()
                && record.steam.is_none()
                && record.install.managed_location()
                && record
                    .install
                    .origin
                    .as_ref()
                    .is_some_and(|id| id.supports_relocation())
                && record
                    .install
                    .managed
                    .as_ref()
                    .is_some_and(|m| m.origin.supports_relocation()),
            "此安装没有可核对的托管目录"
        );
        Ok(Self {
            record: record.clone(),
            ticket: Uuid::new_v4(),
        })
    }

    pub(crate) fn target(&self) -> Target<'_> {
        let install = &self.record.install;
        let library = install
            .managed
            .as_ref()
            .expect("validated managed installation");
        Target {
            library: &library.root,
            library_id: &library.origin,
            category: &install.category,
            root: &install.root,
            origin: install
                .origin
                .as_ref()
                .expect("validated installation origin"),
            ticket: self.ticket,
        }
    }

    /// Commit the intent before the worker can rename the directory.
    pub(crate) fn begin(&self, db: &Connection) -> Result<()> {
        let tx = durable_transaction(db)?;
        let id = self.record.id();
        ensure!(
            db::get(&tx, &id)?.as_ref() == Some(&self.record),
            "安装记录已变化"
        );
        db::verify_exclusive(&tx, &self.record)?;
        tx.execute(
            "INSERT INTO library_uninstalls(id,ticket,record) VALUES(?1,?2,?3)",
            params![
                id,
                self.ticket.to_string(),
                serde_json::to_string(&self.record)?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn isolate(&self, proof: Verified) -> Result<Isolated> {
        self.target().isolate(proof)?;
        Ok(Isolated(self.ticket))
    }

    /// Detachment and the authorization to clear the quarantine are atomic.
    pub(crate) fn commit(&self, db: &Connection, proof: Isolated) -> Result<()> {
        ensure!(proof.0 == self.ticket, "隔离凭据已失效");
        let tx = durable_transaction(db)?;
        let id = self.record.id();
        ensure!(
            db::get(&tx, &id)?.as_ref() == Some(&self.record),
            "安装记录已变化"
        );
        db::verify_exclusive(&tx, &self.record)?;
        let advanced = tx.execute(
            "UPDATE library_uninstalls SET committed=1 WHERE id=?1 AND ticket=?2 AND committed=0",
            params![id, self.ticket.to_string()],
        )?;
        ensure!(advanced == 1, "卸载已失效，请刷新存储管理");
        let mut detached = self.record.clone();
        detached.available = false;
        tx.execute(
            "INSERT INTO detached_games(id,record) VALUES(?1,?2)",
            params![id, serde_json::to_string(&detached)?],
        )?;
        tx.execute("DELETE FROM library WHERE id=?1", [&id])?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn recover(&self, committed: bool) -> Result<()> {
        self.target().recover(committed)
    }

    /// Clear the journal only after the worker durably restores or cleans up.
    pub(crate) fn finish(&self, db: &Connection, committed: bool) -> Result<()> {
        let tx = durable_transaction(db)?;
        let updated = tx.execute(
            "DELETE FROM library_uninstalls WHERE id=?1 AND ticket=?2 AND committed=?3",
            params![self.record.id(), self.ticket.to_string(), committed],
        )?;
        ensure!(updated == 1, "卸载阶段已变化");
        tx.commit()?;
        Ok(())
    }
}

/// The recorded phase, rather than the contents of the old path, determines
/// whether to roll back or clean up. The worker retains failed rows for retry.
pub(crate) fn pending(db: &Connection) -> Result<Vec<(Uninstall, bool)>> {
    let mut stmt =
        db.prepare("SELECT id,ticket,record,committed FROM library_uninstalls ORDER BY rowid")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, bool>(3)?,
        ))
    })?;
    let mut pending = Vec::new();
    for row in rows {
        let (id, ticket, record, committed) = row?;
        let record: Record = serde_json::from_str(&record)?;
        let mut op = Uninstall::new(&record)?;
        op.ticket = Uuid::parse_str(&ticket).context("卸载凭据无效")?;
        ensure!(
            !op.ticket.is_nil() && record.id() == id,
            "卸载凭据与原安装不符"
        );
        pending.push((op, committed));
    }
    Ok(pending)
}

fn durable_transaction(db: &Connection) -> Result<Transaction<'_>> {
    let synchronous: i64 = db.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    ensure!(synchronous >= 2, "卸载事务需要持久的数据库写入");
    Ok(Transaction::new_unchecked(
        db,
        TransactionBehavior::Immediate,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};
    use wdeck_protocol::{Artwork, Runner};
    use wdeck_storage::RootIdentity;
    use wdeck_workflow::{Installation, ManagedRoot};

    fn open(path: &Path) -> Result<Connection> {
        let db = Connection::open(path)?;
        db::configure(&db)?;
        Ok(db)
    }

    fn install(library: &Path, category: &str, name: &str) -> Result<Record> {
        let root = library.join(category).join(name);
        fs::create_dir_all(root.join("bin"))?;
        fs::write(root.join("bin/play.exe"), b"fixture")?;
        Ok(Record {
            install: Installation {
                native_id: None,
                id: Uuid::new_v4(),
                name: name.into(),
                developer: "Fixture Studio".into(),
                category: category.into(),
                details: Default::default(),
                managed: Some(ManagedRoot {
                    root: library.into(),
                    origin: RootIdentity::capture(library)?,
                }),
                position_version: 0,
                origin: Some(RootIdentity::capture(&root)?),
                root,
                entry: "bin/play.exe".into(),
                runner: Runner::Proton,
                art: Artwork::default(),
                vndb_work: None,
                vndb_release: None,
            },
            steam: None,
            options: Default::default(),
            title_override: false,
            art_overrides: 0,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: 1,
            available: true,
        })
    }

    fn publication(db: &Connection, record: &Record) -> Result<()> {
        let state = serde_json::to_string(&wdeck_storage::JobState::Published)?;
        db.execute(
            "INSERT INTO storage_jobs(id,generation,state,plan,prepared,published)
             VALUES(?1,1,?2,'{\"mode\":\"copy\"}','{}',?3)",
            params![
                record.id(),
                state,
                serde_json::json!({"origin":record.install.origin}).to_string()
            ],
        )?;
        Ok(())
    }

    #[test]
    fn restart_rolls_back_precommit_and_retries_postcommit_cleanup() -> Result<()> {
        if !crate::test_process::isolated_proc()? {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("library.sqlite");
        let db = open(&path)?;
        let record = install(&tmp.path().join("Games"), "VN", "Story")?;
        let id = record.id();
        let root = &record.install.root;
        db::save(&db, &record)?;

        let op = Uninstall::new(&record)?;
        op.begin(&db)?;
        assert!(db::save(&db, &record).is_err());
        op.isolate(op.target().prepare(&[])?)?;
        assert!(!root.exists());
        drop(db);

        let db = open(&path)?;
        let [(recover, committed)] = pending(&db)?.try_into().unwrap();
        assert!(!committed);
        assert_eq!(db::get(&db, &id)?.as_ref(), Some(&record));
        assert!(db::detached(&db)?.is_empty());
        fs::create_dir(root)?;
        assert!(recover.recover(committed).is_err());
        assert_eq!(pending(&db)?.len(), 1);
        fs::remove_dir(root)?;
        recover.recover(committed)?;
        recover.finish(&db, committed)?;
        assert!(root.join("bin/play.exe").is_file());

        let op = Uninstall::new(&record)?;
        op.begin(&db)?;
        let isolated = op.isolate(op.target().prepare(&[])?)?;
        op.commit(&db, isolated)?;
        assert!(db::get(&db, &id)?.is_none());
        let detached = db::detached_get(&db, &id)?.unwrap();
        assert!(!detached.available);
        assert_eq!(detached.install, record.install);
        assert!(db::save(&db, &record).is_err());
        drop(db);

        let db = open(&path)?;
        let [(recover, committed)] = pending(&db)?.try_into().unwrap();
        assert!(committed);
        fs::create_dir(root)?;
        fs::write(root.join("keep"), b"new user data")?;
        recover.recover(committed)?;
        recover.recover(committed)?;
        recover.finish(&db, committed)?;
        assert_eq!(fs::read(root.join("keep"))?, b"new user data");
        assert!(pending(&db)?.is_empty());
        Ok(())
    }

    #[test]
    fn exclusive_managed_evidence_and_full_database_durability_are_required() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = open(&tmp.path().join("library.sqlite"))?;
        let record = install(&tmp.path().join("Games"), "VN", "Story")?;
        let mut unmanaged = record.clone();
        unmanaged.install.managed = None;
        assert!(Uninstall::new(&unmanaged).is_err());
        let mut steam = record.clone();
        steam.steam = Some("11".into());
        assert!(Uninstall::new(&steam).is_err());

        db::save(&db, &record)?;
        let mut overlapping = unmanaged;
        overlapping.install.id = Uuid::new_v4();
        overlapping.install.root = record.install.root.join("bin");
        db::save(&db, &overlapping)?;
        let op = Uninstall::new(&record)?;
        assert!(op.begin(&db).is_err());
        assert!(pending(&db)?.is_empty());
        db.execute("DELETE FROM library WHERE id=?1", [overlapping.id()])?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        assert!(op.begin(&db).is_err());
        assert!(pending(&db)?.is_empty());
        assert!(record.install.root.join("bin/play.exe").exists());
        Ok(())
    }

    #[test]
    fn reattach_accepts_an_untouched_seed_and_keeps_the_original_players_progress() -> Result<()> {
        if !crate::test_process::isolated_proc()? {
            return Ok(());
        }
        use super::super::actions::{prepare, verify_attachment};
        use std::os::unix::fs::PermissionsExt;
        use wdeck_saves::SaveStore;
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        let paths = db::Paths {
            home: home.into(),
            data: home.join("data"),
            prefixes: home.join("prefixes"),
            saves: home.join("saves"),
            art: home.join("art"),
            runtime: home.join("runtime"),
            bin: home.join("bin"),
            platform: home.join("platform"),
        };
        fs::create_dir(&paths.prefixes)?;
        let library = home.join("Games");
        let db = open(&home.join("library.sqlite"))?;
        let setup = |contents: &[u8]| -> Result<Record> {
            let mut r = install(&library, "VN", "Game")?;
            r.install.runner = Runner::Native;
            let exe = r.install.root.join("bin/play.exe");
            fs::write(&exe, b"#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
            fs::create_dir(r.install.root.join("save"))?;
            fs::write(r.install.root.join("save/slot.sav"), contents)?;
            Ok(r)
        };
        let old = setup(b"progress")?;
        fs::write(old.install.root.join("Save01.dat"), b"loose")?;
        db::save(&db, &old)?;
        let op = Uninstall::new(&old)?;
        let (proof, guard) = prepare(&paths, &op, &[])?;
        op.begin(&db)?;
        op.commit(&db, op.isolate(proof)?)?;
        op.recover(true)?;
        op.finish(&db, true)?;
        drop(guard);
        let old = db::detached_get(&db, &old.id())?.unwrap();
        let new = setup(b"imported")?;
        for i in 0..513 {
            fs::write(new.install.root.join(format!("asset-{i}")), b"game")?;
        }
        let tx = db.unchecked_transaction()?;
        db::register_workflow(&tx, &new.install, None)?;
        tx.commit()?;
        let new = db::get(&db, &new.id())?.unwrap();
        publication(&db, &new)?;
        let store = SaveStore::open(&paths.saves)?;
        let location = new.install.root.join("save");
        let preserved = new.install.root.join("hold");
        fs::rename(&location, &preserved)?;
        fs::write(&location, b"resource")?;
        assert!(verify_attachment(&paths, &old, &new, &[]).is_err());
        fs::remove_file(&location)?;
        fs::rename(&preserved, &location)?;
        let mut collision = new.clone();
        collision.install.entry = "save/game.exe".into();
        let nested = location.join("game.exe");
        fs::copy(new.install.root.join("bin/play.exe"), &nested)?;
        assert!(verify_attachment(&paths, &old, &collision, &[]).is_err());
        fs::remove_file(&nested)?;
        assert!(db::get(&db, &new.id())?.is_some() && db::detached_get(&db, &old.id())?.is_some());
        let roots = new.roots(&paths);
        let lock = store.lock_for(new.install.id, &roots, new.install.origin.as_ref())?;
        let seed = store.player(&lock, &roots)?.prepare(&Default::default())?;
        let fresh = seed.binds[0].source.join("slot.sav");
        assert!(verify_attachment(&paths, &old, &new, &[]).is_err());
        drop(lock);
        fs::write(&fresh, b"new progress")?;
        assert!(verify_attachment(&paths, &old, &new, &[]).is_err());
        assert_eq!(fs::read(&fresh)?, b"new progress");
        fs::write(&fresh, b"imported")?;
        let link = roots.game.join("link");
        std::os::unix::fs::symlink("bin/play.exe", &link)?;
        assert_eq!(
            verify_attachment(&paths, &old, &new, &[])
                .err()
                .unwrap()
                .to_string(),
            crate::repair::INVALID_PROJECTION
        );
        assert!(db::get(&db, &new.id())?.is_some() && db::detached_get(&db, &old.id())?.is_some());
        fs::remove_file(link)?;
        assert!(!roots.game.join("Save01.dat").exists());
        let proof = verify_attachment(&paths, &old, &new, &[])?;
        assert!(store.lock(old.install.id).is_err() && store.lock(new.install.id).is_err());
        let restored = db::reattach(&db, &old, &new, || Ok(()))?;
        drop(proof);
        let roots = restored.roots(&paths);
        let lock = store.lock_for(old.install.id, &roots, restored.install.origin.as_ref())?;
        let player = store.player(&lock, &roots)?;
        let data = player.prepare_launch(true, &Default::default())?;
        assert_eq!(data.conflicts.len(), 1);
        crate::run::preview_projection(old.install.id, &roots, &data, true)?;
        let folder = data.binds.iter().find(|b| b.directory).unwrap();
        let loose = data.binds.iter().find(|b| !b.directory).unwrap();
        assert_eq!(fs::read(&loose.source)?, b"loose");
        assert_eq!(fs::read(folder.source.join("slot.sav"))?, b"progress");
        assert_eq!(fs::read(folder.target.join("slot.sav"))?, b"imported");
        assert_eq!(fs::read(fresh)?, b"imported");
        drop(lock);
        let op = Uninstall::new(&restored)?;
        assert!(prepare(&paths, &op, &[]).is_err());
        use wdeck_saves::player::Edit;
        let lock = store.lock_for(old.install.id, &roots, restored.install.origin.as_ref())?;
        let player = store.player(&lock, &roots)?;
        player.edit(
            Edit::KeepLocal(data.conflicts[0].clone()),
            &Default::default(),
        )?;
        let excluded = player.edit(Edit::Exclude("save".into()), &Default::default())?;
        assert_eq!(excluded.excluded.len(), 1);
        fs::write(roots.game.join("save/slot.sav"), b"unprotected progress")?;
        drop(lock);
        assert!(prepare(&paths, &op, &[]).is_err());
        assert_eq!(
            fs::read(roots.game.join("save/slot.sav"))?,
            b"unprotected progress"
        );
        assert!(restored.install.root.exists());
        Ok(())
    }

    #[test]
    fn explicit_reattachment_preserves_identity_and_retires_candidate_approvals() -> Result<()> {
        if !crate::test_process::isolated_proc()? {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let db = open(&tmp.path().join("library.sqlite"))?;
        let library = tmp.path().join("Games");
        let mut old = install(&library, "VN", "Original")?;
        old.install.position_version = 4;
        old.favorite = true;
        old.options.locale = "ja_JP.UTF-8".into();
        old.last_played = 321;
        old.install.art.cover = "original-cover".into();
        db::save(&db, &old)?;
        db.execute(
            "INSERT INTO local_playtime VALUES (?1, 126000000000)",
            [old.id()],
        )?;
        let op = Uninstall::new(&old)?;
        op.begin(&db)?;
        let isolated = op.isolate(op.target().prepare(&[])?)?;
        op.commit(&db, isolated)?;
        op.recover(true)?;
        op.finish(&db, true)?;
        let detached = db::detached_get(&db, &old.id())?.unwrap();

        let mut candidate = install(&library, "AVG", "Replacement")?;
        fs::rename(
            candidate.install.root.join("bin/play.exe"),
            candidate.install.root.join("start.exe"),
        )?;
        candidate.install.entry = "start.exe".into();
        let tx = db.unchecked_transaction()?;
        db::register_workflow(&tx, &candidate.install, None)?;
        tx.commit()?;
        let candidate = db::get(&db, &candidate.id())?.unwrap();
        assert!(!db::pristine(&db, &candidate)?);
        publication(&db, &candidate)?;
        assert!(db::pristine(&db, &candidate)?);
        db.execute(
            "INSERT INTO wdeck_layout_choices(owner,native) VALUES(?1,1)",
            [candidate.id()],
        )?;
        assert!(!db::pristine(&db, &candidate)?);
        assert!(db::reattach(&db, &detached, &candidate, || Ok(())).is_err());
        db.execute(
            "DELETE FROM wdeck_layout_choices WHERE owner=?1",
            [candidate.id()],
        )?;

        let watch = wdeck_storage::PathWatch::new(&[&candidate.install.root.join("start.exe")])?;
        assert!(db::reattach(&db, &detached, &candidate, || {
            fs::write(candidate.install.root.join("start.exe"), b"changed")?;
            watch.check()
        })
        .is_err());
        assert!(db::pristine(&db, &candidate)?);
        assert_eq!(db::detached_get(&db, &old.id())?.as_ref(), Some(&detached));
        let restored = db::reattach(&db, &detached, &candidate, || Ok(()))?;
        assert_eq!(restored.install.id, old.install.id);
        assert_eq!(restored.options, old.options);
        assert_eq!(restored.install.name, old.install.name);
        assert_eq!(restored.install.art, old.install.art);
        assert_eq!(restored.last_played, old.last_played);
        let clock = crate::playtime::Clock::default();
        assert_eq!(clock.field(&db, restored.install.id).value, "2 分钟");
        assert_eq!(clock.field(&db, candidate.install.id).value, "暂无记录");
        assert!(restored.favorite && restored.available);
        assert_eq!(restored.install.category, candidate.install.category);
        assert_eq!(restored.install.entry, candidate.install.entry);
        assert_eq!(restored.install.managed, candidate.install.managed);
        assert_eq!(restored.install.position_version, 5);
        let origin = restored.install.origin.as_ref().unwrap();
        assert_eq!(Some(origin), candidate.install.origin.as_ref());
        assert!(db::directory_registration(
            &db,
            restored.install.id,
            origin
        )?);
        assert!(db::get(&db, &candidate.id())?.is_none());
        assert!(db::detached_get(&db, &old.id())?.is_none());
        assert!(db::save(&db, &candidate).is_err());
        assert!(db::save(&db, &old).is_err());
        assert_eq!(db::get(&db, &old.id())?, Some(restored));
        Ok(())
    }

    #[test]
    fn managed_candidate_must_be_new_and_never_edited() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = open(&tmp.path().join("library.sqlite"))?;
        let library = tmp.path().join("Games");
        let earlier = install(&library, "VN", "Earlier")?;
        db::save(&db, &earlier)?;
        publication(&db, &earlier)?;
        assert!(!db::pristine(&db, &earlier)?);

        let fresh = install(&library, "VN", "Fresh")?;
        let tx = db.unchecked_transaction()?;
        db::register_workflow(&tx, &fresh.install, None)?;
        publication(&tx, &fresh)?;
        tx.commit()?;
        let fresh = db::get(&db, &fresh.id())?.unwrap();
        assert!(db::pristine(&db, &fresh)?);
        let mut edited = fresh.install.clone();
        edited.name = "Different title".into();
        let tx = db.unchecked_transaction()?;
        db::register_workflow(&tx, &edited, None)?;
        db::register_workflow(&tx, &fresh.install, None)?;
        tx.commit()?;
        assert_eq!(db::get(&db, &fresh.id())?.as_ref(), Some(&fresh));
        assert!(!db::pristine(&db, &fresh)?);
        Ok(())
    }
}
