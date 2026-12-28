use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wdeck_launcher::{LauncherError, ProcessIdentity, SteamPresence, SteamPresenceKind};
use wdeck_storage::{fs::Dir, RootIdentity};

use super::store::{Handle, Permit, Store};

pub(super) struct Presence {
    pub(super) scan: SteamPresence,
    origins: BTreeMap<PathBuf, (RootIdentity, u64)>,
    all_bound: bool,
}

impl Presence {
    // Unknown product types may still be resolved by the Steam client.
    pub(super) fn game_entry(&self, app: u32) -> bool {
        self.scan
            .products
            .get(&app)
            .is_none_or(|product| product.game)
    }

    pub(super) fn state(&self, app: u32) -> SteamPresenceKind {
        let state = self.scan.state(app);
        if state == SteamPresenceKind::Absent
            && (!self.all_bound || self.scan.observed.elapsed() > Duration::from_secs(60))
        {
            SteamPresenceKind::Unknown
        } else {
            state
        }
    }

    fn verify(&self, app: u32, deadline: Instant) -> wdeck_launcher::Result<()> {
        if !self.all_bound || self.scan.observed.elapsed() > Duration::from_secs(60) {
            return Err(LauncherError::SteamActivityUnknown);
        }
        for (path, (origin, mount)) in &self.origins {
            if Instant::now() >= deadline
                || RootIdentity::capture(path).as_ref().ok() != Some(origin)
                || Dir::open(path).and_then(|dir| dir.mount_id()).ok() != Some(*mount)
            {
                return Err(LauncherError::SteamActivityUnknown);
            }
        }
        self.scan.verify_absent(app, deadline)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub(crate) serial: Uuid,
    pub(crate) app: u32,
    pub(super) list: (Uuid, Uuid),
    pub(crate) client: ProcessIdentity,
}

pub(crate) struct Install {
    pub(crate) receipt: Receipt,
    pub(crate) deadline: Instant,
    pub(super) presence: Arc<Presence>,
    pub(super) permit: Permit,
    pub(super) store: Store,
    pub(super) handle: Handle,
    pub(super) seat: crate::scene::PowerSeat,
}

impl Install {
    pub(crate) fn live(&self) -> bool {
        self.permit.live() && self.seat.current() && Instant::now() < self.deadline
    }

    pub(crate) fn root(&self) -> &Path {
        &self.presence.scan.root
    }

    pub(crate) fn verify(&self) -> wdeck_launcher::Result<()> {
        if wdeck_launcher::default_steam_root().as_deref() != Some(self.root()) {
            return Err(LauncherError::SteamActivityUnknown);
        }
        self.presence.verify(self.receipt.app, self.deadline)
    }

    // Reopen the exact list revision on the launch worker. Checking the
    // in-memory selection alone cannot detect a replaced or removed list.
    pub(super) fn listed(&self) -> bool {
        self.store
            .load(&self.handle, false)
            .is_ok_and(|content| content.games.contains_key(&self.receipt.app))
    }

    pub(crate) fn claim(&self) -> wdeck_launcher::Result<()> {
        if !self.live() || !self.listed() {
            return Err(LauncherError::SteamActivityUnknown);
        }
        self.verify()?;
        if self.live() && self.permit.claim() {
            Ok(())
        } else {
            Err(LauncherError::SteamNotReady)
        }
    }
}

type Bindings = BTreeMap<String, RootIdentity>;
const BINDINGS: &str = "volumes.json";
const BINDING_BYTES: u64 = 64 * 1024;

fn key(path: &Path) -> String {
    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
}

fn binding_file(store: &Dir) -> Result<Bindings> {
    let name = OsStr::new(BINDINGS);
    if !store.has_name(name)? {
        return Ok(Bindings::new());
    }
    let file = store.read(name)?;
    ensure!(file.metadata()?.is_file());
    let mut data = Vec::new();
    file.take(BINDING_BYTES + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= BINDING_BYTES);
    let bindings: Bindings = serde_json::from_slice(&data)?;
    ensure!(
        bindings.len() <= 128
            && bindings
                .keys()
                .all(|key| key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
    );
    Ok(bindings)
}

fn save_bindings(store: &Dir, previous: &Bindings, bindings: &Bindings) -> Result<()> {
    if bindings != previous {
        let name = OsStr::new(BINDINGS);
        let data = serde_json::to_vec(bindings)?;
        ensure!(data.len() as u64 <= BINDING_BYTES && bindings.len() <= 128);
        let stage = format!("volumes-{}.json", Uuid::new_v4());
        let stage = OsStr::new(&stage);
        let mut file = store.create_file(stage, 0o600)?;
        file.write_all(&data)?;
        file.sync_all()?;
        store.sync()?;
        ensure!(&binding_file(store)? == previous, "volume bindings changed");
        if store.has_name(name)? {
            store.rename_exchange(stage, store, name)?;
            store.sync()?;
            store.unlink(stage, false)?;
        } else {
            store.rename_noreplace(stage, store, name)?;
        }
        store.sync()?;
    }
    Ok(())
}

pub(super) fn check(
    root: &Path,
    ids: &BTreeSet<u32>,
    data: &Dir,
    metadata: bool,
    prior: Option<&Presence>,
) -> Result<Arc<Presence>> {
    let mut scan = SteamPresence::scan(root, ids)?;
    let previous = binding_file(data)?;
    let mut bindings = previous.clone();
    let mut origins = BTreeMap::new();
    let primary_mount = Dir::open(&scan.root)?.mount_id()?;
    let primary_key = key(&scan.root);
    let mut proven = true;
    for library in &scan.libraries {
        let path_key = key(library);
        let origin = RootIdentity::capture(library);
        let mount = Dir::open(library).and_then(|dir| dir.mount_id());
        let admissible_new =
            path_key == primary_key || mount.as_ref().is_ok_and(|id| *id != primary_mount);
        match (previous.get(&path_key), origin, mount) {
            (Some(expected), Ok(origin), Ok(mount)) if *expected == origin => {
                origins.insert(library.clone(), (origin, mount));
            }
            (None, Ok(origin), Ok(mount)) if admissible_new && scan.complete() => {
                bindings.insert(path_key, origin.clone());
                origins.insert(library.clone(), (origin, mount));
            }
            _ => proven = false,
        }
    }
    // A temporarily truncated Steam index cannot forget a previously seen library.
    // Prefix keys by the Steam root in future if multiple independently managed roots are supported.
    let present_keys: BTreeSet<_> = scan.libraries.iter().map(|p| key(p)).collect();
    if previous.keys().any(|key| !present_keys.contains(key)) {
        proven = false;
    }
    save_bindings(data, &previous, &bindings)?;
    if metadata {
        scan.products(ids);
    } else if let Some(prior) = prior.filter(|prior| prior.scan.root == scan.root) {
        scan.products.clone_from(&prior.scan.products);
    }
    Ok(Arc::new(Presence {
        scan,
        origins,
        all_bound: proven,
    }))
}
