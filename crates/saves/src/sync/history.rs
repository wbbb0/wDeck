use super::*;
use std::collections::{BTreeMap, BTreeSet};

const RECORD: usize = 16 * 1024;
const HISTORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_HEADS: usize = 128;
const UNDO_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum Kind {
    Save,
    Resolve,
    Undo,
    Delete,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Commit {
    pub game: Uuid,
    pub device: Device,
    pub time_ms: u64,
    pub parents: Vec<String>,
    pub tree: Option<String>,
    pub bytes: u64,
    pub kind: Kind,
    pub start: Option<Start>,
}

impl Commit {
    fn validate(&self, game: Uuid) -> Result<()> {
        self.device.validate()?;
        let shape = match self.kind {
            Kind::Save => self.tree.is_some() && self.parents.len() <= 1,
            Kind::Delete => self.tree.is_none(),
            Kind::Resolve | Kind::Undo => !self.parents.is_empty(),
        };
        if !shape
            || self.game != game
            || self.parents.len() > MAX_HEADS
            || !self.parents.windows(2).all(|p| p[0] < p[1])
            || self.parents.iter().any(|p| !is_hash(p))
            || self.tree.as_ref().is_some_and(|t| !is_hash(t))
            || self
                .start
                .as_ref()
                .and_then(|s| s.tree.as_ref())
                .is_some_and(|t| !is_hash(t))
            || self.bytes > crate::SaveLimits::default().max_bytes
            || (self.tree.is_none() && self.bytes != 0)
        {
            return Err(invalid());
        }
        Ok(())
    }

    // A decision can only select an entire set that was actually offered.
    fn check_choice(&self, records: &BTreeMap<String, Commit>) -> Result<()> {
        let choices = match self.kind {
            Kind::Resolve => &self.parents,
            Kind::Undo => {
                let [id] = self.parents.as_slice() else {
                    return Err(invalid());
                };
                let resolution = records
                    .get(id)
                    .filter(|c| c.kind == Kind::Resolve)
                    .ok_or_else(invalid)?;
                &resolution.parents
            }
            _ => return Ok(()),
        };
        if !choices.iter().any(|id| {
            records
                .get(id)
                .is_some_and(|c| c.tree == self.tree && c.bytes == self.bytes)
        }) {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn version(&self, id: &str) -> Version {
        Version {
            id: id.into(),
            device: self.device.clone(),
            time_ms: self.time_ms,
            bytes: self.bytes,
            deleted: self.tree.is_none(),
            parents: self.parents.clone(),
        }
    }
}

pub(super) struct History {
    game: Uuid,
    records: BTreeMap<String, Commit>,
    bytes: usize,
    pub heads: Vec<String>,
}

impl History {
    pub fn load(store: &mut dyn Store, game: Uuid, cancel: &Cancellation) -> Result<Self> {
        let mut history = Self {
            game,
            records: BTreeMap::new(),
            bytes: 0,
            heads: Vec::new(),
        };
        history.refresh(store, cancel)?;
        Ok(history)
    }

    // An immutable commit is itself the publication marker. No mutable
    // "latest" pointer can hide another writer, including same-device retries.
    pub fn refresh(&mut self, store: &mut dyn Store, cancel: &Cancellation) -> Result<()> {
        check_cancel(cancel)?;
        let names = store.list(&namespace(self.game, "versions"))?;
        if names.len() > MAX_LIST {
            return Err(limit());
        }
        let mut seen = BTreeSet::new();
        for id in names {
            check_cancel(cancel)?;
            if !is_hash(&id) || !seen.insert(id.clone()) {
                return Err(invalid());
            }
            if self.records.contains_key(&id) {
                continue;
            }
            let raw = read(store, self.game, "versions", &id, RECORD)?;
            self.bytes += raw.len();
            if self.bytes > HISTORY_BYTES {
                return Err(limit());
            }
            let commit: Commit = serde_json::from_slice(&raw).map_err(|_| invalid())?;
            commit.validate(self.game)?;
            self.records.insert(id, commit);
        }
        if seen.len() != self.records.len() {
            return Err(changed());
        }
        // Walk from leaves towards roots without recursion; require every
        // parent and reject disconnected cycles, including hidden components.
        let mut children: BTreeMap<&str, usize> =
            self.records.keys().map(|k| (k.as_str(), 0)).collect();
        for record in self.records.values() {
            check_cancel(cancel)?;
            record.check_choice(&self.records)?;
            for p in &record.parents {
                *children.get_mut(p.as_str()).ok_or_else(invalid)? += 1;
            }
        }
        let mut pending: Vec<_> = children
            .iter()
            .filter_map(|(&id, &n)| (n == 0).then_some(id))
            .collect();
        if pending.len() > MAX_HEADS {
            return Err(limit());
        }
        self.heads = pending.iter().map(|&s| s.to_owned()).collect();
        let mut visited = 0;
        while let Some(id) = pending.pop() {
            check_cancel(cancel)?;
            visited += 1;
            for p in &self.records[id].parents {
                let n = children.get_mut(p.as_str()).ok_or_else(invalid)?;
                *n -= 1;
                if *n == 0 {
                    pending.push(p);
                }
            }
        }
        if visited != self.records.len() {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<&Commit> {
        self.records.get(id).ok_or_else(invalid)
    }

    pub fn check_base(&self, base: Option<&Baseline>) -> Result<()> {
        if let Some(base) = base {
            if base.game != self.game
                || base
                    .parent
                    .as_deref()
                    .map(|id| self.get(id))
                    .transpose()?
                    .and_then(|c| c.tree.as_ref())
                    != base.tree.as_ref()
            {
                return Err(changed());
            }
        }
        Ok(())
    }

    pub fn versions(&self) -> Vec<Version> {
        self.heads
            .iter()
            .map(|id| self.records[id].version(id))
            .collect()
    }

    pub fn undo(&self, now: u64) -> Vec<Version> {
        let [id] = self.heads.as_slice() else {
            return Vec::new();
        };
        let head = &self.records[id];
        if head.kind != Kind::Resolve
            || !now
                .checked_sub(head.time_ms)
                .is_some_and(|age| age < UNDO_MS)
        {
            return Vec::new();
        }
        head.parents
            .iter()
            .map(|p| self.records[p].version(p))
            .collect()
    }

    pub fn reserve_versions(&self, store: &mut dyn Store, additional: usize) -> Result<()> {
        if self.records.is_empty() {
            reserve_game(store, self.game)?;
        }
        reserve(self.records.len(), additional)
    }

    pub fn commit(
        &mut self,
        store: &mut dyn Store,
        record: Commit,
        before: Option<String>,
        protection: Option<ProtectedChoice>,
        cancel: &Cancellation,
    ) -> Result<String> {
        record.validate(self.game)?;
        record.check_choice(&self.records)?;
        let data = serde_json::to_vec(&record)?;
        reserve(self.records.len(), 1)?;
        if data.len() > RECORD
            || self.bytes + data.len() > HISTORY_BYTES
            || self
                .heads
                .iter()
                .filter(|id| !record.parents.contains(id))
                .count()
                >= MAX_HEADS
        {
            return Err(limit());
        }
        for p in &record.parents {
            self.get(p)?;
        }
        check_cancel(cancel)?;
        store.authorize(&CommitProof {
            group: self.game,
            device: record.device.id,
            version: digest(&data),
            tree: record.tree,
            publication: Some(record.kind),
            before,
            protection,
            apply_from: None,
            heads: Some(digest(&serde_json::to_vec(&self.heads)?)),
        })?;
        check_cancel(cancel)?;
        let id = publish(store, self.game, "versions", &data)?;
        self.refresh(store, cancel)?;
        self.get(&id)?;
        Ok(id)
    }
}
