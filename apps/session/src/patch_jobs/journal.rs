use super::*;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

const KEY: &str = "patch-publication-v1";
const LIMIT: usize = 16;

#[derive(Clone, Serialize, Deserialize)]
struct Marker {
    id: Uuid,
    install: Uuid,
    app: String,
    game: PathBuf,
    origin: RootIdentity,
    build: String,
    stage: StageIdentity,
}

pub(super) struct Journal {
    entries: Vec<Marker>,
    recovered: Vec<(Uuid, Uuid)>,
}

impl Journal {
    pub(super) fn load(db: &Connection) -> Result<Self> {
        let entries: Vec<Marker> = db::preference(db, KEY)?.unwrap_or_default();
        ensure!(entries.len() <= LIMIT, "补丁记录超出限制");
        let recovered = entries.iter().map(|m| (m.id, m.install)).collect();
        Ok(Self { entries, recovered })
    }

    pub(super) fn recovered(&mut self) -> Option<(Uuid, Uuid)> {
        self.recovered.pop()
    }

    pub(super) fn reviews(&self) -> impl Iterator<Item = (Uuid, &str, &Path)> + '_ {
        self.entries
            .iter()
            .map(|m| (m.id, m.app.as_str(), m.game.as_path()))
    }

    pub(super) fn review(&self, install: Uuid) -> Option<Uuid> {
        self.entries
            .iter()
            .find(|m| m.install == install)
            .map(|m| m.id)
    }

    pub(super) fn admit(&self, target: &Checked) -> Result<()> {
        ensure!(
            self.entries.len() < LIMIT
                && !self.entries.iter().any(|m| m.install == target.install()
                    || m.origin == *target.origin()
                    || lexical_overlap(&m.game, target.path())),
            "请先核实上次补丁安装结果"
        );
        Ok(())
    }

    pub(super) fn begin(
        &mut self,
        db: &Connection,
        id: Uuid,
        target: &Checked,
        stage: StageIdentity,
    ) -> Result<()> {
        self.admit(target)?;
        let mut entries = self.entries.clone();
        entries.push(Marker {
            id,
            install: target.install(),
            app: target.game.app.clone(),
            game: target.path().into(),
            origin: target.origin.clone(),
            build: target.evidence.build_id().into(),
            stage,
        });
        self.store(db, entries)
    }

    pub(super) fn finish(&mut self, db: &Connection, id: Uuid) -> Result<()> {
        let mut entries = self.entries.clone();
        let index = entries
            .iter()
            .position(|m| m.id == id)
            .context("补丁记录已变化")?;
        entries.swap_remove(index);
        self.store(db, entries)?;
        self.recovered.retain(|(job, _)| *job != id);
        Ok(())
    }

    fn store(&mut self, db: &Connection, entries: Vec<Marker>) -> Result<()> {
        ensure!(db.is_autocommit(), "补丁记录需要独立提交");
        db::set(db, KEY, &entries)?;
        self.entries = entries;
        Ok(())
    }
}
