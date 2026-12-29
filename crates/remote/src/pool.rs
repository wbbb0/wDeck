mod preview;
pub use preview::{PreviewError, EXE_PREVIEW_LIMIT};
mod save_remote;
pub use save_remote::SaveRemote;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
    time::{Duration, Instant},
};

use crate::{
    check_parts, pipe::Pipe, private_io::Secret, routes_match, validate, vault, ConnectionInfo,
    DirectoryListing, Endpoint, FileDetails, NetworkError, NetworkSummary, RemotePath, Result,
};

/// An unpublished, root-verified connection. Discarding it releases the
/// reader, clears the secret and removes any staged ciphertext.
pub struct NewConnection {
    info: ConnectionInfo,
    secret: Secret,
    pipe: Pipe,
    staged: Option<vault::Staged>,
}

impl NewConnection {
    pub fn info(&self) -> &ConnectionInfo {
        &self.info
    }
}

#[derive(Clone, Default)]
pub struct Pool {
    slots: Arc<Mutex<HashMap<String, Entry>>>,
    vault: Option<Arc<vault::Vault>>,
}

/// Revokes new and existing access while a worker clears the saved login.
/// Keep it until the catalog owner has applied the result.
pub struct ClearConnection {
    pool: Pool,
    info: ConnectionInfo,
    slot: Arc<Slot>,
    reserved: bool,
    cleared: bool,
}

impl ClearConnection {
    pub fn clear_saved(&mut self, stop: &dyn Fn() -> bool) -> Result<()> {
        let _gate = lock_until(&self.slot.login_gate, stop)?;
        self.pool.remove_saved(&self.info)?;
        self.cleared = true;
        Ok(())
    }

    pub fn finish(mut self, remove: bool) {
        self.release(remove);
    }

    fn release(&mut self, remove: bool) {
        if !std::mem::take(&mut self.reserved) {
            return;
        }
        let mut slots = self.pool.slots.lock().unwrap();
        if let Some(entry) = slots
            .get_mut(&self.info.key)
            .filter(|entry| Arc::ptr_eq(&entry.slot, &self.slot))
        {
            if self.cleared && remove {
                slots.remove(&self.info.key);
            } else {
                entry.forgetting = false;
                if self.cleared {
                    self.slot.login.lock().unwrap().blocked = false;
                }
            }
        }
    }
}

impl Drop for ClearConnection {
    fn drop(&mut self) {
        self.release(false);
    }
}

struct Entry {
    slot: Arc<Slot>,
    forgetting: bool,
}

impl Entry {
    fn replace(&mut self, info: &ConnectionInfo) {
        let same_revision = info.revision == self.slot.revision;
        let mut slot = Slot::new(info, self.slot.vault.clone(), self.slot.login_gate.clone());
        let blocked = self.slot.revoke();
        if same_revision {
            slot.login.get_mut().unwrap().blocked = blocked;
        }
        *self = Self {
            slot: Arc::new(slot),
            forgetting: false,
        };
    }
}

struct Slot {
    key: String,
    endpoint: Endpoint,
    revision: u64,
    vault: Option<Arc<vault::Vault>>,
    vault_key: Option<vault::Key>,
    revoked: AtomicBool,
    generation: AtomicU64,
    remember_session: AtomicBool,
    // One cold verification, explicit login, or vault change per connection.
    // The gate also spans replacement slots during disconnect/reconnect.
    login_gate: Arc<Mutex<()>>,
    login: Mutex<Login>,
    browse: Mutex<Lane>,
    transfer: Mutex<Lane>,
}

#[derive(Default)]
struct Login {
    password: Option<Password>,
    blocked: bool,
}

#[derive(Clone)]
struct Password {
    secret: Arc<Secret>,
    saved: Option<Arc<vault::Record>>,
    keep_for_session: bool,
}

#[derive(Default)]
struct Lane {
    cached: Option<Cached>,
}

struct Cached {
    pipe: Pipe,
    generation: u64,
    last: Instant,
}

impl Slot {
    fn new(
        info: &ConnectionInfo,
        vault: Option<Arc<vault::Vault>>,
        login_gate: Arc<Mutex<()>>,
    ) -> Self {
        Self {
            key: info.key.clone(),
            endpoint: info.endpoint.clone(),
            revision: info.revision,
            vault,
            vault_key: vault::Key::new(info),
            revoked: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            remember_session: AtomicBool::new(info.endpoint.remember_session),
            login_gate,
            login: Mutex::default(),
            browse: Mutex::default(),
            transfer: Mutex::default(),
        }
    }

    fn matches(&self, info: &ConnectionInfo) -> bool {
        self.revision == info.revision && routes_match(&self.endpoint, &info.endpoint)
    }

    fn stopped(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn revoke(&self) -> bool {
        self.revoked.store(true, Ordering::Release);
        let blocked = {
            let mut login = self.login.lock().unwrap();
            login.password = None;
            login.blocked
        };
        self.reset_lanes();
        blocked
    }

    fn reset_lanes(&self) {
        for lane in [&self.browse, &self.transfer] {
            if let Ok(mut lane) = lane.try_lock() {
                lane.cached = None;
            }
        }
    }

    fn vault(&self) -> Option<(&vault::Vault, vault::Key)> {
        Some((self.vault.as_deref()?, self.vault_key?))
    }

    fn cache(&self, lane: &mut Lane, pipe: Pipe, generation: u64) {
        lane.cached = Some(Cached {
            pipe,
            generation,
            last: Instant::now(),
        });
    }

    fn expire(&self, mut busy: bool) {
        if self.stopped() {
            return;
        }
        for lane in [&self.browse, &self.transfer] {
            if let Ok(mut lane) = lane.try_lock() {
                if lane.cached.as_ref().is_some_and(|cached| {
                    cached.generation != self.generation()
                        || cached.last.elapsed() >= crate::BROWSE_IDLE
                }) {
                    lane.cached = None;
                }
                busy |= lane.cached.is_some();
            } else {
                busy = true;
            }
        }
        if !busy && !self.remember_session.load(Ordering::Relaxed) {
            let mut login = self.login.lock().unwrap();
            if login
                .password
                .as_ref()
                .is_some_and(|password| !password.keep_for_session)
            {
                login.password = None;
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    fn password(&self, stopped: &dyn Fn() -> bool) -> Result<Password> {
        {
            let login = self.login.lock().unwrap();
            if login.blocked {
                return Err(NetworkError::Denied);
            }
            if let Some(password) = &login.password {
                return Ok(password.clone());
            }
        }
        let (vault, key) = self.vault().ok_or(NetworkError::Password)?;
        let saved = vault
            .lookup(key, &self.endpoint)?
            .ok_or(NetworkError::Password)?;
        if saved.blocked {
            return Err(NetworkError::Denied);
        }
        let secret = Arc::new(vault.unseal(key, &self.endpoint, &saved, stopped)?);
        Ok(Password {
            secret,
            saved: Some(saved),
            keep_for_session: false,
        })
    }

    fn open(&self, stopped: &dyn Fn() -> bool) -> Result<(Pipe, Option<DirectoryListing>, u64)> {
        // All permission checks on an already-open pipe are directory/file
        // errors. On cold authenticated connections, check the configured
        // root first so a descendant ACL never marks the password as refused.
        if self.endpoint.user.is_empty() {
            let generation = self.generation();
            let pipe = Pipe::start(self.endpoint.clone(), None, stopped)?;
            return Ok((pipe, None, generation));
        }
        let _gate = lock_until(&self.login_gate, stopped)?;
        let generation = self.generation();
        let password = self.password(stopped).inspect_err(|error| {
            if !matches!(error, NetworkError::Cancelled | NetworkError::Password) {
                eprintln!("wDeck network: stage=credentials error={error:?}");
            }
        })?;
        let mut pipe = Pipe::start(self.endpoint.clone(), Some(&password.secret), stopped)?;
        let root = pipe.list(&[], stopped);
        if stopped() {
            return Err(NetworkError::Cancelled);
        }
        {
            let mut login = self.login.lock().unwrap();
            if self.stopped() {
                return Err(NetworkError::Cancelled);
            }
            match &root {
                Ok(_) => login.password = Some(password.clone()),
                Err(NetworkError::Denied) => {
                    // libsmbclient reports EACCES for both login and root ACL
                    // failures. A manual login can retry either case.
                    login.blocked = true;
                    login.password = None;
                    self.generation.fetch_add(1, Ordering::AcqRel);
                }
                Err(_) => (),
            }
        }
        if matches!(root, Err(NetworkError::Denied)) {
            if let (Some((vault, key)), Some(saved)) = (self.vault(), password.saved) {
                // Keep the encrypted value even if recording the failure is
                // unavailable. The in-memory gate still stops both lanes.
                let _ = vault.block(key, &saved, stopped);
            }
        }
        Ok((pipe, Some(root?), generation))
    }
}

impl Pool {
    pub fn with_vault(path: PathBuf) -> Self {
        Self {
            vault: Some(Arc::new(vault::Vault::open(path))),
            ..Self::default()
        }
    }

    pub fn summary(&self, info: ConnectionInfo) -> NetworkSummary {
        let slots = self.slots.lock().unwrap();
        let entry = slots
            .get(&info.key)
            .filter(|entry| entry.slot.matches(&info));
        let slot = entry.map(|entry| &entry.slot);
        let active = slot.filter(|slot| !slot.stopped());
        let busy = entry.is_some_and(|entry| entry.forgetting)
            || active.is_some_and(|slot| Arc::strong_count(slot) > 1);
        let connected = active.is_some_and(|slot| {
            [&slot.browse, &slot.transfer].iter().any(|lane| {
                lane.try_lock().is_ok_and(|lane| {
                    lane.cached
                        .as_ref()
                        .is_some_and(|pipe| pipe.generation == slot.generation())
                })
            })
        });
        let (remembered, blocked) = slot.map_or((false, false), |slot| {
            let login = slot.login.lock().unwrap();
            (login.password.is_some(), login.blocked)
        });
        let (saved, saved_blocked) = if info.endpoint.user.is_empty() {
            (false, false)
        } else {
            self.vault
                .as_ref()
                .zip(vault::Key::new(&info))
                .map_or((false, false), |(vault, key)| {
                    vault.summary(key, &info.endpoint)
                })
        };
        NetworkSummary {
            info,
            connected,
            busy,
            remembered,
            saved,
            blocked: blocked || (!remembered && saved_blocked),
        }
    }

    pub fn expire(&self) {
        for entry in self.slots.lock().unwrap().values() {
            entry.slot.expire(Arc::strong_count(&entry.slot) > 1);
        }
    }

    pub fn disconnect(&self, key: &str) {
        if let Some(entry) = self.slots.lock().unwrap().get(key) {
            entry.slot.revoke();
        }
    }

    pub fn forget(&self, info: &ConnectionInfo) -> Result<()> {
        self.clear(info, false)
    }

    pub fn remove(&self, info: &ConnectionInfo) -> Result<()> {
        self.clear(info, true)
    }

    fn clear(&self, info: &ConnectionInfo, remove: bool) -> Result<()> {
        let mut clearing = self.begin_clear(info)?;
        clearing.clear_saved(&|| false)?;
        clearing.finish(remove);
        Ok(())
    }

    pub fn begin_clear(&self, info: &ConnectionInfo) -> Result<ClearConnection> {
        let mut slots = self.slots.lock().unwrap();
        let entry = slots
            .entry(info.key.clone())
            .or_insert_with(|| self.entry(info));
        if entry.forgetting {
            return Err(NetworkError::Busy);
        }
        // For an older revision, clear only its saved record and preserve
        // the current slot. Both revisions share the login gate.
        let reserved = info.revision >= entry.slot.revision;
        if reserved {
            if info.revision > entry.slot.revision {
                entry.replace(info);
            } else if !entry.slot.matches(info) {
                return Err(NetworkError::Changed);
            }
            entry.forgetting = true;
            entry.slot.revoke();
        }
        Ok(ClearConnection {
            pool: self.clone(),
            info: info.clone(),
            slot: entry.slot.clone(),
            reserved,
            cleared: false,
        })
    }

    fn remove_saved(&self, info: &ConnectionInfo) -> Result<()> {
        if let Some(vault) = &self.vault {
            vault.remove(vault::Key::new(info).ok_or(NetworkError::Invalid)?)?;
        }
        Ok(())
    }

    fn entry(&self, info: &ConnectionInfo) -> Entry {
        Entry {
            slot: Arc::new(Slot::new(info, self.vault.clone(), Arc::default())),
            forgetting: false,
        }
    }

    pub fn access(&self, info: &ConnectionInfo) -> Client {
        let mut slots = self.slots.lock().unwrap();
        let entry = slots
            .entry(info.key.clone())
            .or_insert_with(|| self.entry(info));
        if info.revision < entry.slot.revision
            || (entry.forgetting && info.revision > entry.slot.revision)
            || (info.revision == entry.slot.revision && !entry.slot.matches(info))
        {
            let stale = self.entry(info);
            stale.slot.revoke();
            return Client(stale.slot);
        }
        if info.revision > entry.slot.revision || (entry.slot.stopped() && !entry.forgetting) {
            entry.replace(info);
        }
        entry
            .slot
            .remember_session
            .store(info.endpoint.remember_session, Ordering::Relaxed);
        Client(entry.slot.clone())
    }

    /// Generate the key here, never accept a caller-supplied key for an insert.
    pub fn prepare_new(
        &self,
        info: ConnectionInfo,
        password: String,
        stop: &dyn Fn() -> bool,
    ) -> Result<NewConnection> {
        let secret = Secret::new(password)?;
        if !info.key.is_empty() || info.revision != 0 || info.endpoint.user.is_empty() {
            return Err(NetworkError::Invalid);
        }
        let info = crate::save(&mut Vec::new(), info)?;
        let mut pipe = Pipe::start(info.endpoint.clone(), Some(&secret), stop)?;
        pipe.list(&[], stop)?;
        let staged = if info.save_password {
            let vault = self.vault.as_ref().ok_or(NetworkError::Vault)?;
            let key = vault::Key::new(&info).ok_or(NetworkError::Invalid)?;
            Some(vault.seal(key, &info.endpoint, &secret, stop)?)
        } else {
            None
        };
        if stop() {
            return Err(NetworkError::Cancelled);
        }
        Ok(NewConnection {
            info,
            secret,
            pipe,
            staged,
        })
    }

    pub fn publish_new(&self, prepared: NewConnection) -> Result<()> {
        self.publish_with(prepared, &|| false, |_| Ok(()))
    }

    /// Runs entirely on the creating worker. Only this worker knows the new
    /// key until the catalog owner accepts it. No vault I/O holds the pool
    /// lock. The owner may still refuse after installation (e.g. cancellation
    /// or a failed SQLite transaction), in which case this worker rolls back.
    pub fn publish_with(
        &self,
        prepared: NewConnection,
        stop: &dyn Fn() -> bool,
        commit: impl FnOnce(&ConnectionInfo) -> Result<()>,
    ) -> Result<()> {
        let NewConnection {
            info,
            secret,
            pipe,
            staged,
        } = prepared;
        let mut entry = self.entry(&info);
        let slot = Arc::get_mut(&mut entry.slot).expect("unpublished slot");
        if self.slots.lock().unwrap().contains_key(&info.key) {
            return Err(NetworkError::Changed);
        }
        let saved = if let Some(staged) = staged {
            Some(
                self.vault
                    .as_ref()
                    .ok_or(NetworkError::Vault)?
                    .install(staged, stop)?,
            )
        } else {
            None
        };
        let keep_for_session = saved.is_none();
        slot.login.get_mut().unwrap().password = Some(Password {
            secret: Arc::new(secret),
            saved,
            keep_for_session,
        });
        slot.cache(&mut slot.browse.lock().unwrap(), pipe, slot.generation());
        {
            let mut slots = self.slots.lock().unwrap();
            if slots.contains_key(&info.key) {
                drop(slots);
                if !keep_for_session {
                    self.remove_saved(&info)?;
                }
                return Err(NetworkError::Changed);
            }
            slots.insert(info.key.clone(), entry);
        }
        self.finish_new(&info, stop, commit)
    }

    pub(super) fn finish_new(
        &self,
        info: &ConnectionInfo,
        stop: &dyn Fn() -> bool,
        commit: impl FnOnce(&ConnectionInfo) -> Result<()>,
    ) -> Result<()> {
        let outcome = if stop() {
            Err(NetworkError::Cancelled)
        } else {
            commit(info)
        };
        if outcome.is_err() {
            self.remove(info)?;
        }
        outcome
    }

    pub fn probe(
        endpoint: Endpoint,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<DirectoryListing> {
        let submitted = password.map(Secret::new).transpose()?;
        validate(&endpoint)?;
        let password = if endpoint.user.is_empty() {
            None
        } else {
            Some(submitted.as_ref().ok_or(NetworkError::Password)?)
        };
        let mut pipe = Pipe::start(endpoint, password, cancel)?;
        pipe.list(&[], cancel)
    }
}

fn lock_until<'a, T>(lock: &'a Mutex<T>, stop: &dyn Fn() -> bool) -> Result<MutexGuard<'a, T>> {
    loop {
        if stop() {
            return Err(NetworkError::Cancelled);
        }
        if let Ok(guard) = lock.try_lock() {
            return Ok(guard);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Clone)]
pub struct Client(Arc<Slot>);

/// The authenticated generation of a particular pool slot. A queued action
/// may retain proof without keeping stale credentials or a connection alive.
#[derive(Clone)]
pub struct LoginRevision {
    slot: Weak<Slot>,
    generation: u64,
}

impl LoginRevision {
    /// Check the exact slot without reopening or retaining a dead connection.
    pub fn current(&self) -> bool {
        self.slot
            .upgrade()
            .is_some_and(|slot| self.matches(&slot, self.generation))
    }

    fn matches(&self, slot: &Arc<Slot>, generation: u64) -> bool {
        self.generation == generation
            && !slot.stopped()
            && slot.generation() == generation
            && self.slot.ptr_eq(&Arc::downgrade(slot))
    }
}

impl Client {
    pub fn login_revision(&self) -> LoginRevision {
        LoginRevision {
            slot: Arc::downgrade(&self.0),
            generation: self.0.generation(),
        }
    }

    pub fn login_is_current(&self, login: &LoginRevision) -> bool {
        login.matches(&self.0, self.0.generation())
    }

    pub fn matches(&self, path: &RemotePath) -> bool {
        self.0.key == path.key && self.0.revision == path.revision && !self.0.stopped()
    }

    pub fn authenticate(
        &self,
        password: String,
        remember: bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<()> {
        self.authenticate_list(password, remember, &[], cancel)
            .map(|_| ())
    }

    pub fn authenticate_list(
        &self,
        password: String,
        remember: bool,
        parts: &[String],
        cancel: &dyn Fn() -> bool,
    ) -> Result<DirectoryListing> {
        self.authenticate_listing(password, remember, parts, cancel)
            .map(|(items, _)| items)
    }

    /// Capture the login that produced the listing. Reading the current
    /// generation afterwards could authorize a result from another account.
    pub fn authenticate_listing(
        &self,
        password: String,
        remember: bool,
        parts: &[String],
        cancel: &dyn Fn() -> bool,
    ) -> Result<(DirectoryListing, LoginRevision)> {
        let (generation, items) =
            self.authenticate_secret(Secret::new(password)?, remember, !remember, parts, cancel)?;
        Ok((
            items,
            LoginRevision {
                slot: Arc::downgrade(&self.0),
                generation,
            },
        ))
    }

    fn authenticate_secret(
        &self,
        secret: Secret,
        remember: bool,
        keep_for_session: bool,
        parts: &[String],
        cancel: &dyn Fn() -> bool,
    ) -> Result<(u64, DirectoryListing)> {
        let slot = &self.0;
        let stopped = || slot.stopped() || cancel();
        validate(&slot.endpoint)?;
        check_parts(parts)?;
        if slot.endpoint.user.is_empty() {
            return Err(NetworkError::Invalid);
        }
        if remember && !slot.endpoint.protocol.saves_password() {
            return Err(NetworkError::Vault);
        }
        let _gate = lock_until(&slot.login_gate, &stopped)?;
        let mut pipe = Pipe::start(slot.endpoint.clone(), Some(&secret), &stopped)?;
        let root = pipe.list(&[], &stopped)?;
        let items = if parts.is_empty() {
            root
        } else {
            pipe.list(parts, &stopped)?
        };
        let saved = if remember {
            let (vault, key) = slot.vault().ok_or(NetworkError::Vault)?;
            let staged = vault.seal(key, &slot.endpoint, &secret, &stopped)?;
            Some(vault.install(staged, &stopped)?)
        } else {
            if stopped() {
                return Err(NetworkError::Cancelled);
            }
            None
        };
        let generation = {
            let mut login = slot.login.lock().unwrap();
            if slot.stopped() {
                // A durable rename already committed this login, even if
                // disconnect or forget won the race against the memory cache.
                return if remember {
                    Ok((slot.generation(), items))
                } else {
                    Err(NetworkError::Cancelled)
                };
            }
            *login = Login {
                password: Some(Password {
                    secret: Arc::new(secret),
                    saved,
                    keep_for_session,
                }),
                blocked: false,
            };
            slot.generation.fetch_add(1, Ordering::AcqRel) + 1
        };
        slot.reset_lanes();
        if let Ok(mut lane) = slot.browse.try_lock() {
            if !slot.stopped() {
                slot.cache(&mut lane, pipe, generation);
            }
        }
        Ok((generation, items))
    }

    pub fn use_reader<T, E: From<NetworkError>>(
        &self,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
        action: impl FnOnce(&mut Reader) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.use_lane(&self.0.browse, password, cancel, action)
    }

    /// A private list-only reader tied to an established session or saved
    /// login. It never borrows either cached pipe or changes login state.
    pub fn discovery_reader<'a>(
        &'a self,
        login: &'a LoginRevision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<DiscoveryReader<'a>> {
        let pipe = self.auxiliary_pipe(login, cancel, drop)?;
        Ok(DiscoveryReader {
            client: self,
            login,
            pipe,
        })
    }

    fn auxiliary_pipe(
        &self,
        login: &LoginRevision,
        cancel: &dyn Fn() -> bool,
        started: impl FnOnce(std::thread::JoinHandle<()>),
    ) -> Result<Pipe> {
        let slot = &self.0;
        let stopped = || cancel() || !self.login_is_current(login);
        if stopped() {
            return Err(NetworkError::Cancelled);
        }
        let password = if slot.endpoint.user.is_empty() {
            None
        } else {
            let password = slot.password(&stopped)?;
            if !password.keep_for_session && password.saved.is_none() {
                return Err(NetworkError::Password);
            }
            Some(password.secret)
        };
        Pipe::start_with_owner(
            slot.endpoint.clone(),
            password.as_deref(),
            &stopped,
            started,
        )
    }

    pub fn transfer<T, E: From<NetworkError>>(
        &self,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
        action: impl FnOnce(&mut Reader) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        self.use_lane(&self.0.transfer, password, cancel, action)
    }

    fn use_lane<T, E: From<NetworkError>>(
        &self,
        lane: &Mutex<Lane>,
        password: Option<String>,
        cancel: &dyn Fn() -> bool,
        action: impl FnOnce(&mut Reader) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let slot = &self.0;
        let stopped = || slot.stopped() || cancel();
        let submitted = password.map(Secret::new).transpose()?;
        let authenticated = if !slot.endpoint.user.is_empty() {
            submitted
                .map(|secret| {
                    self.authenticate_secret(secret, false, false, &[], cancel)
                        .map(|(generation, _)| generation)
                })
                .transpose()?
        } else {
            None
        };
        let mut state = lock_until(lane, &stopped)?;
        if authenticated.is_some_and(|generation| generation != slot.generation()) {
            return Err(NetworkError::Cancelled.into());
        }
        let (pipe, root, generation) = match state.cached.take() {
            Some(cached) if cached.generation == slot.generation() => {
                (cached.pipe, None, cached.generation)
            }
            _ => slot.open(&stopped)?,
        };
        let stopped = || {
            stopped()
                || generation != slot.generation()
                || authenticated.is_some_and(|expected| expected != generation)
        };
        if stopped() {
            return Err(NetworkError::Cancelled.into());
        }
        let mut reader = Reader {
            pipe,
            root,
            stopped: &stopped,
            failed: false,
            slot,
            generation,
        };
        let result = action(&mut reader);
        if stopped() {
            return Err(NetworkError::Cancelled.into());
        }
        if result.is_ok() && !reader.failed {
            slot.cache(&mut state, reader.pipe, generation);
        }
        result
    }
}

pub struct DiscoveryReader<'a> {
    client: &'a Client,
    login: &'a LoginRevision,
    pipe: Pipe,
}

impl DiscoveryReader<'_> {
    pub fn list(&mut self, path: &[String], cancel: &dyn Fn() -> bool) -> Result<DirectoryListing> {
        check_parts(path)?;
        let stopped = || cancel() || !self.client.login_is_current(self.login);
        let items = self.pipe.list(path, &stopped)?;
        if stopped() {
            return Err(NetworkError::Cancelled);
        }
        Ok(items)
    }
}

pub struct Reader<'a> {
    pipe: Pipe,
    root: Option<DirectoryListing>,
    stopped: &'a dyn Fn() -> bool,
    failed: bool,
    slot: &'a Arc<Slot>,
    generation: u64,
}

impl Reader<'_> {
    pub fn login_revision(&self) -> LoginRevision {
        LoginRevision {
            slot: Arc::downgrade(self.slot),
            generation: self.generation,
        }
    }

    pub fn same_login(&self, authorized: &LoginRevision) -> bool {
        authorized.matches(self.slot, self.generation)
    }

    pub fn list(&mut self, path: &[String]) -> Result<DirectoryListing> {
        check_parts(path)?;
        let root = self.root.take();
        if path.is_empty() {
            if let Some(items) = root {
                return Ok(items);
            }
        }
        let result = self.pipe.list(path, self.stopped);
        self.failed |= result.is_err();
        result
    }

    /// Revalidate a queued selection on the transfer lane, including every
    /// parent. The listing is fresh, but does not lock the remote filesystem.
    pub fn selected_parent(
        &mut self,
        path: &[String],
        directory: bool,
    ) -> Result<DirectoryListing> {
        check_parts(path)?;
        let (name, parent) = path.split_last().ok_or(NetworkError::Invalid)?;
        for (i, part) in parent.iter().enumerate() {
            self.list(&parent[..i])?.require(part, true)?;
        }
        let listing = self.list(parent)?;
        listing.require(name, directory)?;
        Ok(listing)
    }

    pub fn stream(
        &mut self,
        path: &[String],
        sink: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.read(path, None, 0, &[], i64::MAX as u64, sink)
            .map(|_| ())
    }

    pub fn stat(&mut self, path: &[String]) -> anyhow::Result<FileDetails> {
        check_parts(path)?;
        self.root = None;
        let result = self.pipe.stat(path, self.stopped);
        self.failed |= result.is_err();
        result
    }

    pub fn read(
        &mut self,
        path: &[String],
        expected: Option<FileDetails>,
        offset: u64,
        probes: &[(u64, Vec<u8>)],
        limit: u64,
        sink: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        check_parts(path)?;
        self.root = None;
        let spec = crate::reader::ReadSpec {
            expected,
            offset,
            limit,
            probes: probes
                .iter()
                .map(|(offset, bytes)| (*offset, bytes.len()))
                .collect(),
        };
        spec.validate(spec.expected.as_ref().and_then(|details| details.size))?;
        let result = self
            .pipe
            .stream(path, spec, probes, self.stopped, |_| true, sink);
        self.failed |= result.is_err();
        result
    }

    /// Read from the beginning, checking the opened handle before forwarding any bytes.
    /// This never authorizes a range request or reuse of a previous download.
    pub fn read_fresh(
        &mut self,
        path: &[String],
        limit: u64,
        check_open: impl FnOnce(&FileDetails) -> bool,
        sink: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        check_parts(path)?;
        self.root = None;
        let spec = crate::reader::ReadSpec {
            expected: None,
            offset: 0,
            probes: Vec::new(),
            limit,
        };
        spec.validate(None)?;
        let result = self
            .pipe
            .stream(path, spec, &[], self.stopped, check_open, sink);
        self.failed |= result.is_err();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_revision_requires_the_same_slot_and_lane_generation() {
        let pool = Pool::default();
        let info = info();
        let client = pool.access(&info);
        let approved = client.login_revision();
        let generation = client.0.generation();
        assert!(approved.matches(&client.0, generation));
        let newer = client.0.generation.fetch_add(1, Ordering::AcqRel) + 1;
        assert!(!approved.matches(&client.0, generation));
        assert!(!approved.matches(&client.0, newer));
        let verified = client.login_revision();
        pool.disconnect(&info.key);
        let replacement = pool.access(&info);
        assert!(!verified.matches(&replacement.0, replacement.0.generation()));
    }

    fn info() -> ConnectionInfo {
        crate::save(
            &mut Vec::new(),
            ConnectionInfo {
                endpoint: Endpoint {
                    host: "fixture".into(),
                    port: 445,
                    user: "wdeck".into(),
                    protocol: crate::NetworkProtocol::Smb {
                        share: "games".into(),
                        domain: String::new(),
                    },
                    ..Endpoint::default()
                },
                ..ConnectionInfo::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn directory_proof_expires_with_its_login_even_if_the_endpoint_did_not_change() {
        let pool = Pool::default();
        let info = info();
        let client = pool.access(&info);
        let proof = client.login_revision();
        assert!(proof.current());
        client.0.generation.fetch_add(1, Ordering::AcqRel);
        assert!(!proof.current());
        let replacement = client.login_revision();
        assert!(replacement.current());
        pool.disconnect(&info.key);
        assert!(!replacement.current());
        assert!(pool.access(&info).login_revision().current());
        assert!(!replacement.current());
    }

    #[test]
    fn discovery_cannot_reopen_a_one_shot_or_revoked_login() {
        let pool = Pool::default();
        let connection = info();
        let client = pool.access(&connection);
        let login = client.login_revision();
        let password = Arc::new(Secret::new("fixture".into()).unwrap());
        client.0.login.lock().unwrap().password = Some(Password {
            secret: password.clone(),
            saved: None,
            keep_for_session: false,
        });
        assert!(matches!(
            client.discovery_reader(&login, &|| false),
            Err(NetworkError::Password)
        ));
        assert!(Arc::ptr_eq(
            &password,
            &client
                .0
                .login
                .lock()
                .unwrap()
                .password
                .as_ref()
                .unwrap()
                .secret,
        ));
        pool.disconnect(&connection.key);
        assert!(matches!(
            client.discovery_reader(&login, &|| false),
            Err(NetworkError::Cancelled)
        ));
    }

    #[test]
    fn stale_revisions_cannot_replace_the_current_slot() {
        let original = info();
        let mut next = original.clone();
        next.revision += 1;
        next.endpoint.user = "other".into();
        let pool = Pool::default();
        let previous = pool.access(&original);
        let current = pool.access(&next);
        assert!(!previous.matches(&original.root()));
        assert!(current.matches(&next.root()));
        assert!(!pool.access(&original).matches(&original.root()));

        let mut mismatched = next.clone();
        mismatched.endpoint.host = "wrong-device".into();
        assert!(!pool.access(&mismatched).matches(&mismatched.root()));
        assert_eq!(pool.forget(&mismatched), Err(NetworkError::Changed));
        pool.forget(&original).unwrap();
        assert!(current.matches(&next.root()));
        assert!(Arc::ptr_eq(&pool.access(&next).0, &current.0));
    }

    #[test]
    fn forget_advances_unopened_revisions() {
        let original = info();
        let pool = Pool::default();
        pool.forget(&original).unwrap();

        let mut catalog = vec![original.clone()];
        let mut next = original.clone();
        next.endpoint.user = "second".into();
        let next = crate::save(&mut catalog, next).unwrap();
        pool.forget(&next).unwrap();
        assert!(!pool.access(&original).matches(&original.root()));

        let mut last = next.clone();
        last.endpoint.user = "third".into();
        let last = crate::save(&mut catalog, last).unwrap();
        pool.forget(&last).unwrap();
        assert!(!pool.access(&next).matches(&next.root()));
        assert!(pool.access(&last).matches(&last.root()));
    }

    #[test]
    fn permanent_removal_evicts_the_slot_and_revokes_existing_handles() {
        let info = info();
        let pool = Pool::default();
        let handle = pool.access(&info);
        assert!(handle.matches(&info.root()));
        pool.remove(&info).unwrap();
        assert!(!handle.matches(&info.root()));
        assert!(!pool.slots.lock().unwrap().contains_key(&info.key));
    }

    #[test]
    fn one_time_explicit_login_survives_pipe_expiry_but_not_disconnection() {
        let original = info();
        let mut catalog = vec![original.clone()];
        let mut edited = original.clone();
        edited.endpoint.remember_session = true;
        let edited = crate::save(&mut catalog, edited).unwrap();
        let pool = Pool::default();
        let client = pool.access(&original);
        assert_eq!(edited.root(), original.root());
        assert!(Arc::ptr_eq(&pool.access(&edited).0, &client.0));
        assert!(client.0.remember_session.load(Ordering::Relaxed));
        drop(client);

        let set_secret = |client: &Client, keep_for_session| {
            client.0.login.lock().unwrap().password = Some(Password {
                secret: Arc::new(Secret::new("session-only fixture".into()).unwrap()),
                saved: None,
                keep_for_session,
            });
        };

        let client = pool.access(&original);
        set_secret(&client, false);
        drop(client);
        pool.expire();
        assert!(!pool.summary(original.clone()).remembered);

        let client = pool.access(&original);
        set_secret(&client, true);
        drop(client);
        pool.expire();
        assert!(pool.summary(original.clone()).remembered);
        pool.disconnect(&original.key);
        let summary = pool.summary(original);
        assert!(!summary.remembered && !summary.saved);
    }

    #[test]
    fn forget_revokes_before_waiting_for_inflight_login() {
        let info = info();
        let pool = Pool::default();
        let client = pool.access(&info);
        let guard = client.0.login_gate.lock().unwrap();
        let root = info.root();
        std::thread::scope(|threads| {
            let forgetting = threads.spawn(|| pool.forget(&info));
            let timeout = Instant::now() + Duration::from_secs(2);
            while client.matches(&root) && Instant::now() < timeout {
                std::thread::yield_now();
            }
            let old_revoked = !client.matches(&root);
            let concurrent_revoked = !pool.access(&info).matches(&root);
            drop(guard);
            forgetting.join().unwrap().unwrap();
            assert!(old_revoked && concurrent_revoked);
        });
        assert!(pool.access(&info).matches(&root));
        assert!(!client.matches(&root));
        assert_eq!(
            client.transfer(None, &|| false, |_| Ok::<_, NetworkError>(())),
            Err(NetworkError::Cancelled)
        );
    }

    #[test]
    fn staged_clear_keeps_access_revoked_until_the_owner_finishes() -> Result<()> {
        let info = info();
        let mut next = info.clone();
        next.revision += 1;
        let pool = Pool::default();
        let client = pool.access(&info);
        let gate = client.0.login_gate.lock().unwrap();
        // The actor can reserve and revoke while the login gate is occupied.
        let mut clear = pool.begin_clear(&info)?;
        assert!(!client.matches(&info.root()));
        assert!(!pool.access(&info).matches(&info.root()));
        assert!(!pool.access(&next).matches(&next.root()));
        assert!(matches!(pool.begin_clear(&info), Err(NetworkError::Busy)));
        assert_eq!(clear.clear_saved(&|| true), Err(NetworkError::Cancelled));
        drop(gate);

        clear.clear_saved(&|| false)?;
        assert!(!pool.access(&info).matches(&info.root()));
        clear.finish(false);
        assert!(pool.access(&info).matches(&info.root()));
        assert!(!client.matches(&info.root()));
        Ok(())
    }

    #[test]
    fn default_pool_and_guests_keep_no_saved_state() {
        let mut info = info();
        info.endpoint.user.clear();
        let pool = Pool::default();
        let client = pool.access(&info);
        assert_eq!(
            client.authenticate("dummy".into(), true, &|| false),
            Err(NetworkError::Invalid)
        );
        assert!(!pool.summary(info.clone()).saved);
        pool.forget(&info).unwrap();
        assert!(!client.matches(&info.root()));
    }
}
