use super::format::{invalid, Generation, Header, Source};
use super::transport::changed;
use crate::snapshot::{self, read_record, write_record};
use crate::{fail, InstallGuard, Result, SaveIssue, SaveStore, SnapshotKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use uuid::Uuid;

const STATE: &str = "exchange.json";
const MAX_RECEIPTS: usize = 8192;
const MAX_PEERS: usize = 128;
pub(crate) const PROVENANCE: &str = "received.json";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub id: Uuid,
    pub snapshot: Uuid,
    pub source: Source,
    pub source_time: u64,
    pub generation: Option<Generation>,
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Published {
    pub stage: Uuid,
    pub name: String,
    pub id: Uuid,
    pub generation: Generation,
    pub fingerprint: [u8; 32],
    pub version: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pair {
    pub directory: Uuid,
    pub origin: Uuid,
    pub install: Uuid,
    pub common: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Highest {
    origin: Uuid,
    install: Uuid,
    generation: Generation,
    fingerprint: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u32,
    pub origin: Uuid,
    pub sequence: u64,
    pub pair: Option<Pair>,
    pub outgoing: Option<Published>,
    pub last_published: Option<Published>,
    pub pending: Option<Receipt>,
    pub pending_pair: Option<Pair>,
    receipts: BTreeMap<Uuid, Receipt>,
    highest: Vec<Highest>,
}

impl State {
    pub fn open(store: &SaveStore, lock: &InstallGuard) -> Result<Self> {
        let mut state = Self::load(lock)?;
        state.recover_receive(store, lock)?;
        Ok(state)
    }

    pub fn recover_existing(store: &SaveStore, lock: &InstallGuard) -> Result<()> {
        if lock.room.has_name(OsStr::new(STATE))? {
            Self::open(store, lock)?;
        }
        Ok(())
    }

    fn load(lock: &InstallGuard) -> Result<Self> {
        if !lock.room.has_name(OsStr::new(STATE))? {
            let state = Self {
                version: 1,
                origin: Uuid::new_v4(),
                sequence: 0,
                pair: None,
                outgoing: None,
                last_published: None,
                pending: None,
                pending_pair: None,
                receipts: BTreeMap::new(),
                highest: Vec::new(),
            };
            write_record(&lock.room, STATE, &state)?;
            return Ok(state);
        }
        let state: Self = read_record(&lock.room, STATE)?;
        if state.version != 1
            || state.origin.is_nil()
            || state.receipts.len() > MAX_RECEIPTS
            || state.highest.len() > MAX_PEERS
        {
            return Err(invalid());
        }
        Ok(state)
    }

    pub fn save(&self, lock: &InstallGuard) -> Result<()> {
        let name = format!(".exchange-state-{}", Uuid::new_v4());
        write_record(&lock.room, &name, self)?;
        lock.room
            .rename_exchange(OsStr::new(&name), &lock.room, OsStr::new(STATE))?;
        lock.room.sync()?;
        lock.room.unlink(OsStr::new(&name), false)?;
        lock.room.sync()?;
        Ok(())
    }

    pub fn check(&self, header: &Header, fingerprint: [u8; 32]) -> Result<Option<&Receipt>> {
        let existing = self.receipts.get(&header.id);
        if existing.is_some_and(|r| r.fingerprint != fingerprint || r.source != header.source) {
            return Err(changed());
        }
        if let Some(generation) = header.generation {
            if let Some(highest) = self.highest.iter().find(|h| {
                h.origin == header.source.origin
                    && h.install == header.source.install
                    && h.generation.directory == generation.directory
            }) {
                if generation.sequence < highest.generation.sequence
                    || (generation.sequence == highest.generation.sequence
                        && highest.fingerprint != fingerprint)
                {
                    return Err(changed());
                }
            } else if self.highest.len() == MAX_PEERS {
                return Err(fail(SaveIssue::Limit, "too many approved save sources"));
            }
        }
        if existing.is_none() && self.receipts.len() == MAX_RECEIPTS {
            return Err(fail(SaveIssue::Limit, "save package history is full"));
        }
        Ok(existing)
    }

    fn finish(&mut self, receipt: Receipt) {
        if let Some(generation) = receipt.generation {
            self.highest.retain(|h| {
                !(h.origin == receipt.source.origin
                    && h.install == receipt.source.install
                    && h.generation.directory == generation.directory)
            });
            self.highest.push(Highest {
                origin: receipt.source.origin,
                install: receipt.source.install,
                generation,
                fingerprint: receipt.fingerprint,
            });
        }
        self.receipts.insert(receipt.id, receipt);
        if let Some(pair) = self.pending_pair.take() {
            self.pair = Some(pair);
        }
        self.pending = None;
    }

    pub fn recover_receive(&mut self, store: &SaveStore, lock: &InstallGuard) -> Result<()> {
        let Some(receipt) = self.pending.clone() else {
            return Ok(());
        };
        let parent = snapshot::store_dir(lock)?;
        if parent.has_name(OsStr::new(&receipt.snapshot.to_string()))? {
            let (dir, manifest) = snapshot::open_snapshot(store, lock, receipt.snapshot)?;
            let found: Receipt = read_record(&dir, PROVENANCE)?;
            if manifest.summary.kind != SnapshotKind::Received || found != receipt {
                return Err(changed());
            }
            // The builder syncs every blob and the provenance before publication.
            // Re-read the verified payload before making the progress record final.
            snapshot::verify_payload(&dir, &manifest, &crate::Cancellation::default())?;
            self.finish(receipt);
        } else {
            snapshot::discard_unpublished(lock, receipt.snapshot)?;
            self.pending = None;
            self.pending_pair = None;
        }
        self.save(lock)
    }

    pub fn record(&mut self, lock: &InstallGuard, receipt: Receipt) -> Result<()> {
        self.finish(receipt);
        self.save(lock)
    }
}
