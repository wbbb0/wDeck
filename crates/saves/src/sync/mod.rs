//! Immutable per-game save sync on a passive store. See README.md for the
//! transaction boundary and the caller's responsibility for local generations.
mod history;
mod payload;
mod worker;

use crate::{check_cancel, fail, Cancellation, Result, SaveIssue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;
pub use worker::{confirm_choice, inspect_commit, launch_base, run};

/// All paths are scoped to the configured remote folder. Missing directory
/// listings are empty. Never silently truncate a list or replace an object.
pub trait Store {
    fn list(&mut self, path: &[String]) -> Result<Vec<String>>;
    fn get(&mut self, path: &[String], limit: usize) -> Result<Option<Vec<u8>>>;
    /// Called only at the irreversible version boundary, after staging and
    /// validation. Session-backed stores persist this proof before granting.
    fn authorize(&mut self, _proof: &CommitProof) -> Result<()> {
        Ok(())
    }
    /// Publish complete bytes atomically. False means the name already exists.
    fn put(&mut self, path: &[String], data: &[u8]) -> Result<bool>;
    /// Only for this device's expiring activity hint.
    fn replace(&mut self, path: &[String], data: &[u8]) -> Result<()>;
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: Uuid,
    pub name: String,
}

impl Device {
    fn validate(&self) -> Result<()> {
        if self.id.is_nil()
            || self.name.trim().is_empty()
            || self.name.len() > 128
            || self.name.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        Ok(())
    }
}

pub struct Request<'a> {
    pub game: Uuid,
    pub device: &'a Device,
    pub now_ms: u64,
    pub local: Option<&'a Path>,
    pub output: &'a Path,
    pub base: Option<&'a Baseline>,
    pub operation: Operation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Operation {
    Inspect,
    Sync,
    Upload,
    Choose {
        ticket: Ticket,
        version: Option<String>,
    },
    Delete {
        ticket: Ticket,
    },
    Undo {
        ticket: Ticket,
        version: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Status {
    Current,
    Ahead,
    Behind,
    Uploaded,
    Downloaded,
    Deleted,
    Conflict,
    Stale,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub status: Status,
    pub base: Option<Baseline>,
    pub ticket: Ticket,
    pub heads: Vec<Version>,
    pub undo: Vec<Version>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub id: String,
    pub device: Device,
    pub time_ms: u64,
    pub bytes: u64,
    pub deleted: bool,
    pub parents: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Start {
    tree: Option<String>,
}

/// Version installed locally and the actual launch snapshot, which can differ
/// after offline play. None as a parent means an independent branch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    game: Uuid,
    parent: Option<String>,
    tree: Option<String>,
    start: Start,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    game: Uuid,
    device: Uuid,
    heads: Vec<String>,
    base: Option<Baseline>,
    local: Option<String>,
}

// A protective Save is an intermediate step of a choice. Its only parent
// may cease to be a head before the user-selected resolution is published.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProtectedChoice {
    selected: Option<String>,
    old_head: Option<String>,
    saved: Option<String>,
}

/// One immutable record identifies the exact tree, parents, author and action.
/// A later grant supersedes the first only after the earlier record was read
/// back and the history validated. No save data or remote credentials here.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommitProof {
    group: Uuid,
    device: Uuid,
    version: String,
    tree: Option<String>,
    publication: Option<history::Kind>,
    before: Option<String>,
    heads: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protection: Option<ProtectedChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    apply_from: Option<([u8; 32], bool)>,
}

impl CommitProof {
    pub fn group(&self) -> Uuid {
        self.group
    }

    pub fn device(&self) -> Uuid {
        self.device
    }

    /// When a local exchange did not change the revision, the pre-image
    /// still distinguishes an absent save from a valid set with zero files.
    pub fn has_tree_at(&self, revision: [u8; 32]) -> bool {
        match self.apply_from {
            Some((prior, present)) if prior == revision => present,
            Some(_) => self.tree.is_some(),
            None => self.before.is_some(),
        }
    }

    /// Only the worker holding the installation guard may apply this outcome.
    pub fn apply(result: &Outcome, revision: [u8; 32], had_tree: bool) -> Result<Self> {
        if !matches!(result.status, Status::Downloaded | Status::Deleted) {
            return Err(invalid());
        }
        let base = result.base.as_ref().ok_or_else(invalid)?;
        Ok(Self {
            group: base.game,
            device: result.ticket.device,
            version: base.parent.clone().ok_or_else(invalid)?,
            tree: base.tree.clone(),
            publication: None,
            before: None,
            heads: None,
            protection: None,
            apply_from: Some((revision, had_tree)),
        })
    }
}

impl Baseline {
    pub fn game(&self) -> Uuid {
        self.game
    }

    /// Whether the actual local snapshot exists, including a valid empty tree.
    /// A provisional offline launch can have a tree but no published parent.
    pub fn has_tree(&self) -> bool {
        self.start.tree.is_some()
    }
}

const ROOT: &str = "sync-v1";
const BLOCK: usize = 4 * 1024 * 1024;
// The remote reader counts hidden staging and SMB lock entries before
// filtering. Leave room for those and competing writers. Reading an old
// directory must not depend on whether we could still append to it.
const MAX_LIST: usize = 32_768;
const APPEND_LIMIT: usize = MAX_LIST - 1024;
const LEASES: &str = "leases";
const MAX_DEVICES: usize = 256;

fn reserve(current: usize, additional: usize) -> Result<()> {
    if current > MAX_LIST || (additional != 0 && current.saturating_add(additional) > APPEND_LIMIT)
    {
        return Err(limit());
    }
    Ok(())
}

// Return true for an existing name; no new slot is needed in that case.
fn reserve_name(store: &mut dyn Store, directory: &[String], name: &str) -> Result<bool> {
    let names = store.list(directory)?;
    let exists = names.iter().any(|n| n == name);
    reserve(names.len(), usize::from(!exists))?;
    Ok(exists)
}

fn reserve_game(store: &mut dyn Store, game: Uuid) -> Result<()> {
    reserve_name(store, &[ROOT.into()], &game.simple().to_string())?;
    Ok(())
}

fn invalid() -> anyhow::Error {
    fail(
        SaveIssue::InvalidSnapshot,
        "invalid or incomplete sync data",
    )
}
fn changed() -> anyhow::Error {
    fail(SaveIssue::Changed, "save sync source or history changed")
}
fn limit() -> anyhow::Error {
    fail(SaveIssue::Limit, "save sync limit exceeded")
}
fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn is_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn namespace(game: Uuid, kind: &str) -> [String; 3] {
    [ROOT.into(), game.simple().to_string(), kind.into()]
}

fn key(game: Uuid, kind: &str, id: &str) -> [String; 4] {
    let [root, game, kind] = namespace(game, kind);
    [root, game, kind, id.into()]
}

fn read(store: &mut dyn Store, game: Uuid, kind: &str, id: &str, max: usize) -> Result<Vec<u8>> {
    if !is_hash(id) {
        return Err(invalid());
    }
    let bytes = store.get(&key(game, kind, id), max)?.ok_or_else(invalid)?;
    if bytes.len() > max || digest(&bytes) != id {
        return Err(invalid());
    }
    Ok(bytes)
}

fn publish(store: &mut dyn Store, game: Uuid, kind: &str, data: &[u8]) -> Result<String> {
    if data.len() > BLOCK {
        return Err(limit());
    }
    let id = digest(data);
    store.put(&key(game, kind, &id), data)?;
    // A racing creator must have supplied the very same content.
    read(store, game, kind, &id, data.len())?;
    Ok(id)
}

fn parse_id(s: &str) -> Result<Uuid> {
    let id = Uuid::parse_str(s).map_err(|_| invalid())?;
    if id.is_nil() || id.simple().to_string() != s {
        return Err(invalid());
    }
    Ok(id)
}

pub fn games(store: &mut dyn Store) -> Result<Vec<Uuid>> {
    let names = store.list(&[ROOT.into()])?;
    if names.len() > MAX_LIST {
        return Err(limit());
    }
    let mut result = Vec::new();
    for name in names {
        let game = parse_id(&name)?;
        if !store.list(&namespace(game, "versions"))?.is_empty() {
            result.push(game);
        }
    }
    result.sort_unstable();
    result.dedup();
    Ok(result)
}

#[derive(Serialize, Deserialize)]
struct Hint {
    device: Device,
    time_ms: u64,
    active: bool,
}

pub fn heartbeat(
    store: &mut dyn Store,
    game: Uuid,
    device: &Device,
    now_ms: u64,
    active: bool,
) -> Result<()> {
    device.validate()?;
    if game.is_nil() {
        return Err(invalid());
    }
    let id = device.id.simple().to_string();
    let leases = store.list(&namespace(game, LEASES))?;
    if leases.is_empty() {
        reserve_game(store, game)?;
    }
    if leases.len() >= MAX_DEVICES && !leases.contains(&id) {
        return Err(limit());
    }
    store.replace(
        &key(game, LEASES, &id),
        &serde_json::to_vec(&Hint {
            device: device.clone(),
            time_ms: now_ms,
            active,
        })?,
    )
}

/// Optional hints are never admission checks. Ignore stale, corrupt and
/// future-dated records. The caller can also ignore transport failure here.
pub fn active_devices(
    store: &mut dyn Store,
    game: Uuid,
    me: Uuid,
    now_ms: u64,
) -> Result<Vec<Device>> {
    let names = store.list(&namespace(game, LEASES))?;
    if names.len() > MAX_DEVICES {
        return Err(limit());
    }
    let mut devices = Vec::new();
    for name in names {
        let Ok(id) = parse_id(&name) else { continue };
        if id == me {
            continue;
        }
        let Some(data) = store.get(&key(game, LEASES, &name), 1024)? else {
            continue;
        };
        let Ok(h) = serde_json::from_slice::<Hint>(&data) else {
            continue;
        };
        if h.active
            && h.device.id == id
            && h.device.validate().is_ok()
            && now_ms
                .checked_sub(h.time_ms)
                .is_some_and(|age| age < 90_000)
        {
            devices.push(h.device);
        }
    }
    Ok(devices)
}

#[cfg(test)]
mod tests;
